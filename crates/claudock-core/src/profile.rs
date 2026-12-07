use crate::MonitorError;
use fs2::FileExt;
use regex::Regex;
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use sha2::{Digest, Sha256};
use std::cmp::Ordering;
use std::collections::HashSet;
use std::env;
use std::fs::{self, File, OpenOptions};
use std::io::Read;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::thread;
use std::time::{Duration, Instant};
use unicode_normalization::UnicodeNormalization;
use uuid::Uuid;

const MAXIMUM_REGISTRY_BYTES: u64 = 2_097_152;
const MAXIMUM_CLAUDE_STATE_BYTES: u64 = 10_485_760;
const REGISTRY_LOCK_WAIT: Duration = Duration::from_secs(5);

/// Authentication kinds used by both registries. `codex` lives in the companion
/// `codex-profiles.json` registry because Swift readers decode only Claude kinds.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum ProfileAuthKind {
    #[default]
    Subscription,
    ApiKey,
    ConsoleLogin,
    Endpoint,
    Vertex,
    Codex,
}

impl ProfileAuthKind {
    pub fn is_console(self) -> bool {
        matches!(self, Self::ApiKey | Self::ConsoleLogin)
    }

    pub fn is_endpoint(self) -> bool {
        self == Self::Endpoint
    }

    pub fn tracks_credit(self) -> bool {
        matches!(self, Self::ApiKey | Self::ConsoleLogin | Self::Vertex)
    }
}

impl Serialize for ProfileAuthKind {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        serializer.serialize_str(match self {
            Self::Subscription => "subscription",
            Self::ApiKey => "apiKey",
            Self::ConsoleLogin => "consoleLogin",
            Self::Endpoint => "endpoint",
            Self::Vertex => "vertex",
            Self::Codex => "codex",
        })
    }
}

impl<'de> Deserialize<'de> for ProfileAuthKind {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        match String::deserialize(deserializer)?.as_str() {
            "subscription" => Ok(Self::Subscription),
            "apiKey" => Ok(Self::ApiKey),
            "consoleLogin" => Ok(Self::ConsoleLogin),
            "endpoint" => Ok(Self::Endpoint),
            "vertex" => Ok(Self::Vertex),
            "codex" => Ok(Self::Codex),
            other => Err(serde::de::Error::custom(format!(
                "unknown profile auth kind {other}"
            ))),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct EndpointConfiguration {
    #[serde(rename = "baseURL")]
    pub base_url: String,
    pub model: String,
    #[serde(default, rename = "behavesAs", skip_serializing_if = "Option::is_none")]
    pub behaves_as: Option<String>,
}

impl EndpointConfiguration {
    /// Host (with `:port` when explicitly present) for display, matching `Endpoint.swift`.
    pub fn host(&self) -> String {
        match reqwest::Url::parse(&self.base_url) {
            Ok(url) => match url.host_str() {
                Some(host) => match url.port() {
                    Some(port) => format!("{host}:{port}"),
                    None => host.to_owned(),
                },
                None => self.base_url.clone(),
            },
            Err(_) => self.base_url.clone(),
        }
    }

    pub fn validated_base_url(raw: &str) -> Result<String, MonitorError> {
        if raw.len() > 2048 || !raw.bytes().all(|b| (0x21..=0x7E).contains(&b)) {
            return Err(MonitorError::InvalidResponse);
        }
        let lower = raw.to_ascii_lowercase();
        if !lower.starts_with("https://") || raw.contains('?') || raw.contains('#') {
            return Err(MonitorError::InvalidResponse);
        }
        let authority = raw[8..].split('/').next().unwrap_or("");
        if authority.contains('@') {
            return Err(MonitorError::InvalidResponse);
        }
        let mut parsed = reqwest::Url::parse(raw).map_err(|_| MonitorError::InvalidResponse)?;
        if parsed.scheme() != "https"
            || parsed.host_str().is_none_or(str::is_empty)
            || !parsed.username().is_empty()
            || parsed.password().is_some()
            || parsed.query().is_some()
            || parsed.fragment().is_some()
        {
            return Err(MonitorError::InvalidResponse);
        }
        if let Some(port) = parsed.port()
            && port == 0
        {
            return Err(MonitorError::InvalidResponse);
        }
        let host = parsed.host_str().unwrap().to_ascii_lowercase();
        let trimmed_path = parsed.path().trim_end_matches('/').to_owned();
        parsed
            .set_host(Some(&host))
            .map_err(|_| MonitorError::InvalidResponse)?;
        parsed.set_path(&trimmed_path);
        let mut normalized = parsed.to_string();
        if trimmed_path.is_empty() && normalized.ends_with('/') {
            normalized.pop();
        }
        Ok(normalized)
    }

    pub fn is_valid_normalized(&self) -> bool {
        static MODEL_RE: OnceLock<Regex> = OnceLock::new();
        static BEHAVES_RE: OnceLock<Regex> = OnceLock::new();
        let model_re = MODEL_RE
            .get_or_init(|| Regex::new(r"^[A-Za-z0-9._:/-]+(\[1m\])?$").expect("valid regex"));
        let behaves_re = BEHAVES_RE
            .get_or_init(|| Regex::new(r"^claude-[a-z0-9][a-z0-9.-]*$").expect("valid regex"));
        if self.model.len() > 128 || !model_re.is_match(&self.model) {
            return false;
        }
        if let Some(behaves) = &self.behaves_as
            && (behaves.len() > 128 || !behaves_re.is_match(behaves))
        {
            return false;
        }
        Self::validated_base_url(&self.base_url).is_ok_and(|norm| norm == self.base_url)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct VertexConfiguration {
    pub project: String,
    pub region: String,
}

impl VertexConfiguration {
    pub fn is_valid(&self) -> bool {
        static PROJECT_RE: OnceLock<Regex> = OnceLock::new();
        static REGION_RE: OnceLock<Regex> = OnceLock::new();
        let project_re = PROJECT_RE
            .get_or_init(|| Regex::new(r"^[a-z][a-z0-9-]{4,28}[a-z0-9]$").expect("valid regex"));
        let region_re = REGION_RE
            .get_or_init(|| Regex::new(r"^[a-z0-9]+(?:-[a-z0-9]+)*$").expect("valid regex"));
        project_re.is_match(&self.project)
            && self.region.len() <= 63
            && region_re.is_match(&self.region)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Profile {
    pub command: String,
    #[serde(rename = "configDirectory")]
    pub config_directory: String,
    #[serde(default, rename = "isVertex")]
    pub is_vertex: bool,
    #[serde(
        default,
        rename = "discoveryNote",
        skip_serializing_if = "Option::is_none"
    )]
    pub discovery_note: Option<String>,
    #[serde(
        default,
        rename = "registryID",
        skip_serializing_if = "Option::is_none"
    )]
    pub registry_id: Option<String>,
    #[serde(default)]
    pub managed: bool,
    #[serde(default, rename = "authKind", skip_serializing_if = "is_subscription")]
    pub auth_kind: ProfileAuthKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub endpoint: Option<EndpointConfiguration>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vertex: Option<VertexConfiguration>,
}

fn is_subscription(kind: &ProfileAuthKind) -> bool {
    *kind == ProfileAuthKind::Subscription
}

impl Profile {
    pub fn new(command: impl Into<String>, config_directory: impl Into<String>) -> Self {
        Self {
            command: command.into(),
            config_directory: config_directory.into(),
            is_vertex: false,
            discovery_note: None,
            registry_id: None,
            managed: false,
            auth_kind: ProfileAuthKind::Subscription,
            endpoint: None,
            vertex: None,
        }
    }

    pub fn id(&self) -> String {
        self.registry_id
            .clone()
            .unwrap_or_else(|| self.command.clone())
    }

    pub fn name(&self) -> String {
        if self.command == "claude" {
            "default".to_owned()
        } else if let Some(rest) = self.command.strip_prefix("claude-") {
            rest.to_owned()
        } else if let Some(rest) = self.command.strip_prefix("codex-") {
            rest.to_owned()
        } else {
            self.command.clone()
        }
    }

    pub fn valid_config_directory(&self) -> bool {
        valid_path(&self.config_directory)
    }

    pub fn supports_subscription_usage(&self) -> bool {
        self.auth_kind == ProfileAuthKind::Subscription
            && self.discovery_note.is_none()
            && !self.is_vertex
            && !self.config_directory.is_empty()
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Registry {
    version: u32,
    profiles: Vec<Profile>,
    #[serde(default, rename = "suppressedCommands")]
    suppressed_commands: Vec<String>,
    #[serde(default, rename = "suppressedDirectories")]
    suppressed_directories: Vec<String>,
    #[serde(default, rename = "subscriptionOnlyMigration")]
    subscription_only_migration: Option<u32>,
}

impl Default for Registry {
    fn default() -> Self {
        Self {
            version: 1,
            profiles: Vec::new(),
            suppressed_commands: Vec::new(),
            suppressed_directories: Vec::new(),
            subscription_only_migration: Some(1),
        }
    }
}

pub struct ProfileStore;

impl ProfileStore {
    pub fn directory(home: impl AsRef<Path>) -> PathBuf {
        Self::directory_checked(home.as_ref())
            .unwrap_or_else(|_| home.as_ref().join("Library/Application Support/Claudock"))
    }

    fn directory_checked(home: &Path) -> Result<PathBuf, MonitorError> {
        if let Ok(path) = env::var("CLAUDOCK_REGISTRY")
            && !path.is_empty()
        {
            if !valid_path(&path) {
                return Err(MonitorError::Io(
                    "registry path must be absolute".to_owned(),
                ));
            }
            return Ok(Path::new(&path)
                .parent()
                .unwrap_or_else(|| Path::new("/"))
                .to_path_buf());
        }
        if let Ok(path) = env::var("CLAUDOCK_REGISTRY_DIR")
            && !path.is_empty()
        {
            if !valid_path(&path) {
                return Err(MonitorError::Io(
                    "registry directory must be absolute".to_owned(),
                ));
            }
            return Ok(PathBuf::from(path));
        }
        Ok(home.join("Library/Application Support/Claudock"))
    }

    pub fn registry_path(home: impl AsRef<Path>) -> PathBuf {
        if let Ok(path) = env::var("CLAUDOCK_REGISTRY")
            && !path.is_empty()
        {
            return PathBuf::from(path);
        }
        Self::directory(home).join("profiles.json")
    }

    pub fn codex_path(home: impl AsRef<Path>) -> PathBuf {
        Self::directory(home).join("codex-profiles.json")
    }

    /// Reads `profiles.json` (v1–v4) and optional `codex-profiles.json` (v1) under a
    /// shared `.registry-lock` `flock` (waiting up to 5 seconds).
    pub fn load(home: impl AsRef<Path>) -> Result<Vec<Profile>, MonitorError> {
        let home = home.as_ref();
        let dir = Self::directory_checked(home)?;
        ensure_private_directory(&dir)?;
        let lock = open_registry_lock(&dir.join(".registry-lock"))?;
        lock_shared_with_timeout(&lock, REGISTRY_LOCK_WAIT)?;

        let result = (|| {
            let main_path = if let Ok(path) = env::var("CLAUDOCK_REGISTRY")
                && !path.is_empty()
            {
                PathBuf::from(path)
            } else {
                dir.join("profiles.json")
            };
            let codex_path = dir.join("codex-profiles.json");

            let mut main_profiles = match read_registry(&main_path, false)? {
                Some(registry) => registry.profiles,
                None => vec![Profile::new(
                    "claude",
                    home.join(".claude").to_string_lossy().into_owned(),
                )],
            };
            main_profiles.sort_by(claude_profile_order);

            let mut codex_profiles = match read_registry(&codex_path, true)? {
                Some(registry) => registry.profiles,
                None => Vec::new(),
            };
            codex_profiles.sort_by(claude_profile_order);

            // Combined registry IDs must be unique across main + codex.
            let mut seen_ids = HashSet::new();
            for p in main_profiles.iter().chain(codex_profiles.iter()) {
                if !seen_ids.insert(p.id()) {
                    return Err(MonitorError::InvalidResponse);
                }
            }

            main_profiles.extend(codex_profiles);
            Ok(main_profiles)
        })();

        let _ = lock.unlock();
        result
    }

    pub fn service_suffix(profile: &Profile) -> String {
        service_suffix(&profile.command, &profile.config_directory)
    }

    pub fn service_name(profile: &Profile) -> String {
        service_name(&profile.command, &profile.config_directory)
    }

    pub fn console_login_service(profile: &Profile) -> String {
        console_login_service(&profile.command, &profile.config_directory)
    }

    pub fn namespaced_service(prefix: &str, profile: &Profile) -> String {
        namespaced_service(prefix, &profile.command, &profile.config_directory)
    }

    /// Reads `oauthAccount.emailAddress` from `~/.claude.json` (for default `claude`)
    /// or `<config_directory>/.claude.json`, bounded to 10 MiB.
    pub fn email(profile: &Profile, home: impl AsRef<Path>) -> Option<String> {
        let path = if profile.command == "claude" {
            home.as_ref().join(".claude.json")
        } else {
            PathBuf::from(&profile.config_directory).join(".claude.json")
        };
        let file = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC)
            .open(&path)
            .ok()?;
        let metadata = file.metadata().ok()?;
        if !metadata.is_file() || metadata.len() > MAXIMUM_CLAUDE_STATE_BYTES {
            return None;
        }
        let mut data = Vec::with_capacity((metadata.len() as usize).min(65_536));
        file.take(MAXIMUM_CLAUDE_STATE_BYTES + 1)
            .read_to_end(&mut data)
            .ok()?;
        if data.len() as u64 > MAXIMUM_CLAUDE_STATE_BYTES {
            return None;
        }
        let root: serde_json::Value = serde_json::from_slice(&data).ok()?;
        root.get("oauthAccount")?
            .get("emailAddress")?
            .as_str()
            .map(str::to_owned)
    }
}

pub fn service_suffix(command: &str, config_directory: &str) -> String {
    if command == "claude" {
        return String::new();
    }
    let normalized: String = config_directory.nfc().collect();
    let digest = Sha256::digest(normalized.as_bytes());
    format!("-{}", hex_lower(&digest[..4]))
}

pub fn service_name(command: &str, config_directory: &str) -> String {
    format!(
        "Claude Code-credentials{}",
        service_suffix(command, config_directory)
    )
}

pub fn console_login_service(command: &str, config_directory: &str) -> String {
    format!("Claude Code{}", service_suffix(command, config_directory))
}

pub fn namespaced_service(prefix: &str, command: &str, config_directory: &str) -> String {
    let digest = Sha256::digest(service_name(command, config_directory).as_bytes());
    format!("{prefix}{}", hex_lower(&digest))
}

fn read_registry(path: &Path, codex: bool) -> Result<Option<Registry>, MonitorError> {
    let Some(file) = safe_read_file(path, MAXIMUM_REGISTRY_BYTES, false)? else {
        return Ok(None);
    };
    let mut data = Vec::new();
    file.take(MAXIMUM_REGISTRY_BYTES + 1)
        .read_to_end(&mut data)?;
    if data.len() as u64 > MAXIMUM_REGISTRY_BYTES {
        return Err(MonitorError::InvalidResponse);
    }
    let registry: Registry =
        serde_json::from_slice(&data).map_err(|_| MonitorError::InvalidResponse)?;
    validate_registry(&registry, codex)?;
    Ok(Some(registry))
}

fn validate_registry(registry: &Registry, codex: bool) -> Result<(), MonitorError> {
    if registry.version == 0
        || registry.version > 4
        || (codex && registry.version != 1)
        || registry.profiles.len() > 1_000
        || registry.suppressed_commands.len() > 10_000
        || registry.suppressed_directories.len() > 10_000
    {
        return Err(MonitorError::InvalidResponse);
    }

    let mut ids = HashSet::with_capacity(registry.profiles.len());
    let mut commands = HashSet::with_capacity(registry.profiles.len());
    let mut default_count = 0usize;

    for profile in &registry.profiles {
        let Some(id) = profile.registry_id.as_deref() else {
            return Err(MonitorError::InvalidResponse);
        };
        if Uuid::parse_str(id).is_err() || !ids.insert(id) || !commands.insert(&profile.command) {
            return Err(MonitorError::InvalidResponse);
        }
        if profile.command == "claude" {
            if codex {
                return Err(MonitorError::InvalidResponse);
            }
            default_count += 1;
        } else if !valid_command(&profile.command, codex) {
            return Err(MonitorError::InvalidResponse);
        }
        let has_valid_dir = valid_path(&profile.config_directory)
            || (profile.config_directory.is_empty() && profile.discovery_note.is_some());
        if !has_valid_dir {
            return Err(MonitorError::InvalidResponse);
        }
        if codex {
            if profile.auth_kind != ProfileAuthKind::Codex {
                return Err(MonitorError::InvalidResponse);
            }
        } else if profile.auth_kind == ProfileAuthKind::Codex {
            return Err(MonitorError::InvalidResponse);
        }
        if profile.auth_kind != ProfileAuthKind::Subscription && !profile.managed {
            return Err(MonitorError::InvalidResponse);
        }
        if (profile.auth_kind == ProfileAuthKind::Endpoint) != profile.endpoint.is_some() {
            return Err(MonitorError::InvalidResponse);
        }
        if let Some(ep) = &profile.endpoint
            && !ep.is_valid_normalized()
        {
            return Err(MonitorError::InvalidResponse);
        }
        if (profile.auth_kind == ProfileAuthKind::Vertex) != profile.vertex.is_some() {
            return Err(MonitorError::InvalidResponse);
        }
        if let Some(vx) = &profile.vertex
            && !vx.is_valid()
        {
            return Err(MonitorError::InvalidResponse);
        }
        if profile.managed {
            let name = profile.name();
            if profile.command == "claude"
                || profile.is_vertex
                || profile.discovery_note.is_some()
                || name.eq_ignore_ascii_case("default")
                || !valid_managed_name(&name)
            {
                return Err(MonitorError::InvalidResponse);
            }
        }
    }

    if (!codex && default_count != 1) || (codex && default_count != 0) {
        return Err(MonitorError::InvalidResponse);
    }

    let mut suppressed_cmds = HashSet::with_capacity(registry.suppressed_commands.len());
    for cmd in &registry.suppressed_commands {
        if cmd == "claude" || !valid_command(cmd, codex) || !suppressed_cmds.insert(cmd) {
            return Err(MonitorError::InvalidResponse);
        }
    }

    let mut suppressed_dirs = HashSet::with_capacity(registry.suppressed_directories.len());
    for dir in &registry.suppressed_directories {
        if !valid_path(dir) || !suppressed_dirs.insert(dir) {
            return Err(MonitorError::InvalidResponse);
        }
    }

    Ok(())
}

fn valid_command(command: &str, codex: bool) -> bool {
    let prefix = if codex { "codex-" } else { "claude-" };
    let Some(rest) = command.strip_prefix(prefix) else {
        return false;
    };
    !rest.is_empty()
        && rest
            .chars()
            .all(|c| c.is_alphanumeric() || c == '_' || c == '-')
}

fn valid_managed_name(name: &str) -> bool {
    static NAME_RE: OnceLock<Regex> = OnceLock::new();
    let re =
        NAME_RE.get_or_init(|| Regex::new(r"^[a-zA-Z0-9][a-zA-Z0-9_-]{0,39}$").expect("regex"));
    re.is_match(name)
}

pub(crate) fn ensure_private_directory(dir: &Path) -> Result<(), MonitorError> {
    if let Some(parent) = dir.parent() {
        fs::create_dir_all(parent)?;
    }
    match fs::symlink_metadata(dir) {
        Ok(_) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            if let Err(err) = fs::create_dir(dir)
                && err.kind() != std::io::ErrorKind::AlreadyExists
            {
                return Err(err.into());
            }
        }
        Err(e) => return Err(e.into()),
    }
    let meta = fs::symlink_metadata(dir)?;
    if !meta.file_type().is_dir() || meta.uid() != unsafe { libc::geteuid() } {
        return Err(MonitorError::Io(
            "registry directory is unavailable or unsafe".to_owned(),
        ));
    }
    let dir_file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(dir)?;
    dir_file.set_permissions(fs::Permissions::from_mode(0o700))?;
    Ok(())
}

fn open_registry_lock(path: &Path) -> Result<File, MonitorError> {
    let file = OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC)
        .open(path)?;
    let metadata = file.metadata()?;
    if !metadata.is_file() || metadata.nlink() != 1 || metadata.uid() != unsafe { libc::geteuid() }
    {
        return Err(MonitorError::InvalidResponse);
    }
    file.set_permissions(fs::Permissions::from_mode(0o600))?;
    Ok(file)
}

fn lock_shared_with_timeout(file: &File, wait: Duration) -> Result<(), MonitorError> {
    let deadline = Instant::now() + wait;
    loop {
        match FileExt::try_lock_shared(file) {
            Ok(()) => return Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                if Instant::now() >= deadline {
                    return Err(MonitorError::Io("profile registry is busy".to_owned()));
                }
                thread::sleep(Duration::from_millis(20));
            }
            Err(e) => return Err(MonitorError::Io(e.to_string())),
        }
    }
}

/// Opens a bounded, owned regular file without following symlinks.
pub(crate) fn safe_read_file(
    path: &Path,
    limit: u64,
    private: bool,
) -> Result<Option<File>, MonitorError> {
    let file = match OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC)
        .open(path)
    {
        Ok(file) => file,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(MonitorError::Io(e.to_string())),
    };
    let metadata = file.metadata()?;
    if !metadata.is_file()
        || metadata.nlink() != 1
        || metadata.uid() != unsafe { libc::geteuid() }
        || metadata.len() > limit
    {
        return Err(MonitorError::Io(
            "store file is unavailable or unsafe".to_owned(),
        ));
    }
    if private && metadata.permissions().mode() & 0o077 != 0 {
        return Err(MonitorError::Io("store file is not private".to_owned()));
    }
    Ok(Some(file))
}

pub(crate) fn valid_path(path: &str) -> bool {
    path.starts_with('/') && !path.bytes().any(|b| b == 0 || b == b'\n' || b == b'\r')
}

pub(crate) fn hex_lower(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        use std::fmt::Write as _;
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}

fn claude_profile_order(a: &Profile, b: &Profile) -> Ordering {
    if a.command == b.command {
        return Ordering::Equal;
    }
    if a.command == "claude" {
        return Ordering::Less;
    }
    if b.command == "claude" {
        return Ordering::Greater;
    }
    natural_cmp(&a.command, &b.command)
}

/// Deterministic natural ordering matching Go CLI `naturalLess` / macOS `localizedStandardCompare`.
fn natural_cmp(a: &str, b: &str) -> Ordering {
    let left_lower = a.to_ascii_lowercase();
    let right_lower = b.to_ascii_lowercase();
    let mut l = left_lower.as_bytes();
    let mut r = right_lower.as_bytes();
    while !l.is_empty() && !r.is_empty() {
        if l[0].is_ascii_digit() && r[0].is_ascii_digit() {
            let li = l.iter().take_while(|b| b.is_ascii_digit()).count();
            let ri = r.iter().take_while(|b| b.is_ascii_digit()).count();
            let lx = trim_leading_zeros(&l[..li]);
            let rx = trim_leading_zeros(&r[..ri]);
            match lx.len().cmp(&rx.len()).then_with(|| lx.cmp(rx)) {
                Ordering::Equal => {
                    l = &l[li..];
                    r = &r[ri..];
                }
                ord => return ord,
            }
        } else {
            match l[0].cmp(&r[0]) {
                Ordering::Equal => {
                    l = &l[1..];
                    r = &r[1..];
                }
                ord => return ord,
            }
        }
    }
    l.len().cmp(&r.len()).then_with(|| a.cmp(b))
}

fn trim_leading_zeros(bytes: &[u8]) -> &[u8] {
    let idx = bytes.iter().position(|&b| b != b'0').unwrap_or(bytes.len());
    &bytes[idx..]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn service_name_matches_swift_and_nfc_normalizes() {
        assert_eq!(
            service_name("claude", "/Users/test/.claude"),
            "Claude Code-credentials"
        );
        assert_eq!(
            console_login_service("claude", "/Users/test/.claude"),
            "Claude Code"
        );
        // NFD "cafe\u{0301}" vs NFC "caf\u{00e9}" must hash identically.
        let nfd = "/Users/test/cafe\u{0301}";
        let nfc = "/Users/test/caf\u{00e9}";
        assert_eq!(
            service_name("claude-cafe", nfd),
            service_name("claude-cafe", nfc)
        );
        assert!(service_name("claude-cafe", nfc).starts_with("Claude Code-credentials-"));
        assert_eq!(service_name("claude-cafe", nfc).len(), 23 + 9);
    }

    #[test]
    fn namespaced_services_use_full_sha256_of_oauth_service() {
        let profile = Profile::new("claude", "/Users/test/.claude");
        let expected_hash = hex_lower(&Sha256::digest(b"Claude Code-credentials"));
        assert_eq!(
            ProfileStore::namespaced_service("Claudock-apikey-", &profile),
            format!("Claudock-apikey-{expected_hash}")
        );
        assert_eq!(
            ProfileStore::namespaced_service("Claudock-endpointkey-", &profile),
            format!("Claudock-endpointkey-{expected_hash}")
        );
        assert_eq!(
            ProfileStore::namespaced_service("Claudock-inference-", &profile),
            format!("Claudock-inference-{expected_hash}")
        );
    }

    #[test]
    fn loads_v4_registry_and_codex_companion_with_ordering() {
        let dir = tempfile::tempdir().unwrap();
        let claudock = dir.path().join("Library/Application Support/Claudock");
        fs::create_dir_all(&claudock).unwrap();
        let id1 = Uuid::new_v4().to_string().to_uppercase();
        let id2 = Uuid::new_v4().to_string().to_uppercase();
        let id3 = Uuid::new_v4().to_string().to_uppercase();
        let id4 = Uuid::new_v4().to_string().to_uppercase();
        let id5 = Uuid::new_v4().to_string().to_uppercase();
        let main_json = serde_json::json!({
            "version": 4,
            "subscriptionOnlyMigration": 1,
            "suppressedCommands": [],
            "suppressedDirectories": [],
            "profiles": [
                {
                    "command": "claude-acct10",
                    "configDirectory": "/tmp/a10",
                    "isVertex": false,
                    "managed": true,
                    "registryID": id2
                },
                {
                    "command": "claude",
                    "configDirectory": "/tmp/default",
                    "isVertex": false,
                    "managed": false,
                    "registryID": id1
                },
                {
                    "command": "claude-acct2",
                    "configDirectory": "/tmp/a2",
                    "isVertex": false,
                    "managed": true,
                    "registryID": id3,
                    "authKind": "endpoint",
                    "endpoint": {
                        "baseURL": "https://api.deepseek.com/anthropic",
                        "model": "deepseek-flash",
                        "behavesAs": "claude-sonnet-4-6"
                    }
                },
                {
                    "command": "claude-vx",
                    "configDirectory": "/tmp/vx",
                    "isVertex": false,
                    "managed": true,
                    "registryID": id4,
                    "authKind": "vertex",
                    "vertex": {
                        "project": "my-gcp-project",
                        "region": "us-east5"
                    }
                }
            ]
        });
        fs::write(
            claudock.join("profiles.json"),
            serde_json::to_vec_pretty(&main_json).unwrap(),
        )
        .unwrap();
        let codex_json = serde_json::json!({
            "version": 1,
            "suppressedCommands": [],
            "suppressedDirectories": [],
            "profiles": [
                {
                    "command": "codex-work",
                    "configDirectory": "/tmp/codex-work",
                    "isVertex": false,
                    "managed": true,
                    "registryID": id5,
                    "authKind": "codex"
                }
            ]
        });
        fs::write(
            claudock.join("codex-profiles.json"),
            serde_json::to_vec_pretty(&codex_json).unwrap(),
        )
        .unwrap();

        let profiles = ProfileStore::load(dir.path()).unwrap();
        let commands: Vec<_> = profiles.iter().map(|p| p.command.as_str()).collect();
        assert_eq!(
            commands,
            vec![
                "claude",
                "claude-acct2",
                "claude-acct10",
                "claude-vx",
                "codex-work"
            ]
        );
        assert_eq!(
            profiles[1].endpoint.as_ref().unwrap().host(),
            "api.deepseek.com"
        );
        assert_eq!(profiles[4].name(), "work");
        assert_eq!(profiles[4].auth_kind, ProfileAuthKind::Codex);
    }

    #[test]
    fn reads_email_for_default_and_named_profiles() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path();
        fs::write(
            home.join(".claude.json"),
            r#"{"oauthAccount":{"emailAddress":"default@example.com"}}"#,
        )
        .unwrap();
        let named_dir = home.join("acct");
        fs::create_dir_all(&named_dir).unwrap();
        fs::write(
            named_dir.join(".claude.json"),
            r#"{"oauthAccount":{"emailAddress":"named@example.com"}}"#,
        )
        .unwrap();

        let p_default = Profile::new("claude", home.join(".claude").to_string_lossy());
        let p_named = Profile::new("claude-work", named_dir.to_string_lossy());
        assert_eq!(
            ProfileStore::email(&p_default, home).as_deref(),
            Some("default@example.com")
        );
        assert_eq!(
            ProfileStore::email(&p_named, home).as_deref(),
            Some("named@example.com")
        );
    }
}
