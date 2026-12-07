pub mod discovery;
pub mod shared_state;
pub mod workspace;

pub use discovery::ProfileDiscovery;
pub use shared_state::{
    SharedWorkspaceSyncOptions, SharedWorkspaceSyncReport, claude_json_path,
    is_isolated_claude_json_key, is_isolated_project_key,
};
pub use workspace::{
    CANONICAL_DIRECTORIES, PreparedWorkspace, SharedProfileWorkspace, SubscriptionConfiguration,
    is_excluded_from_workspace_sharing,
};

use crate::MonitorError;
use crate::secrets::{
    APIKeyError, APIKeyStore, ConsoleAPIKey, EndpointAPIKey, EndpointKeyError, EndpointKeyStore,
};
use fs2::FileExt;
use regex::Regex;
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use sha2::{Digest, Sha256};
use std::cmp::Ordering;
use std::collections::{BTreeMap, HashSet};
use std::env;
use std::fmt;
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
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

// ---------------------------------------------------------------------------
// Error types (`Sources/UsageCore/{Endpoint,ProfileManager}.swift`)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EndpointError {
    InvalidBaseURL,
    InvalidModel,
    InvalidBehavesAs,
}

impl EndpointError {
    pub fn code(&self) -> &'static str {
        match self {
            Self::InvalidBaseURL => "invalid_base_url",
            Self::InvalidModel => "invalid_model",
            Self::InvalidBehavesAs => "invalid_behaves_as",
        }
    }
}

impl fmt::Display for EndpointError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidBaseURL => f.write_str(
                "Use the endpoint's https URL, such as https://api.deepseek.com/anthropic: a host and optional path, without a user name, password, query, or fragment.",
            ),
            Self::InvalidModel => f.write_str(
                "Use one model id of letters, digits, and . _ : / - (at most 128 characters), optionally ending in [1m], such as deepseek-flash.",
            ),
            Self::InvalidBehavesAs => f.write_str(
                "--behaves-as takes the full id of a model Claude Code knows, such as claude-sonnet-4-6, or none; an alias such as sonnet does not work.",
            ),
        }
    }
}

impl std::error::Error for EndpointError {}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ManagementError {
    InvalidName,
    ReservedName,
    DuplicateName,
    DuplicateDirectory,
    MissingProfile,
    ProtectedProfile,
    UnresolvedProfile,
    DirectoryExists,
    InvalidDirectory,
    InvalidManagedFiles,
    ConcurrentChange,
    Busy,
    UnsupportedShellFile,
    IoFailure,
    UnsupportedKindChange,
    NotEndpointProfile,
    InvalidVertex,
    InvalidVertexAdc,
    Unsupported(String),
    Endpoint(EndpointError),
    ApiKey(APIKeyError),
    EndpointKey(EndpointKeyError),
}

impl ManagementError {
    pub fn code(&self) -> &'static str {
        match self {
            Self::InvalidName => "invalid_name",
            Self::ReservedName => "reserved_name",
            Self::DuplicateName => "duplicate_name",
            Self::DuplicateDirectory => "duplicate_directory",
            Self::MissingProfile => "missing_profile",
            Self::ProtectedProfile => "protected_profile",
            Self::UnresolvedProfile => "unresolved_profile",
            Self::DirectoryExists => "directory_exists",
            Self::InvalidDirectory => "invalid_directory",
            Self::InvalidManagedFiles => "invalid_managed_files",
            Self::ConcurrentChange => "concurrent_change",
            Self::Busy => "busy",
            Self::UnsupportedShellFile => "unsupported_shell_file",
            Self::IoFailure => "io_failure",
            Self::UnsupportedKindChange => "unsupported_kind_change",
            Self::NotEndpointProfile => "not_endpoint_profile",
            Self::InvalidVertex => "invalid_vertex",
            Self::InvalidVertexAdc => "invalid_vertex_adc",
            Self::Unsupported(_) => "unsupported",
            Self::Endpoint(e) => e.code(),
            Self::ApiKey(e) => e.code(),
            Self::EndpointKey(e) => e.code(),
        }
    }
}

impl fmt::Display for ManagementError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidName => f.write_str(
                "Use 1–40 letters, numbers, underscores, or hyphens, starting with a letter or number.",
            ),
            Self::ReservedName => f.write_str(
                "The profile names ‘default’ and ‘auto’ are reserved. Choose another name.",
            ),
            Self::DuplicateName => {
                f.write_str("A Claude profile with that name already exists. Choose another name.")
            }
            Self::DuplicateDirectory => f.write_str(
                "That config path uses the same Claude credential store as an existing profile. Choose a different config path.",
            ),
            Self::MissingProfile => f.write_str(
                "This profile changed or was removed. Refresh the account list and try again.",
            ),
            Self::ProtectedProfile => f.write_str(
                "The default Claude profile and Vertex profiles cannot be renamed or removed here.",
            ),
            Self::UnresolvedProfile => f.write_str(
                "This wrapper's config folder is unresolved. Import its actual config folder before renaming it.",
            ),
            Self::DirectoryExists => {
                f.write_str("That account folder already exists. Choose a different folder.")
            }
            Self::InvalidDirectory => f.write_str(
                "Choose an existing folder with an absolute path. Paths cannot contain line breaks or null characters.",
            ),
            Self::InvalidManagedFiles => f.write_str(
                "Claudock's profile registry is invalid or was edited externally. Restore it from a backup before making changes.",
            ),
            Self::ConcurrentChange => {
                f.write_str("The profile registry changed while saving. Refresh and try again.")
            }
            Self::Busy => {
                f.write_str("Another profile update is in progress. Wait a moment and try again.")
            }
            Self::UnsupportedShellFile => f.write_str(
                "The .zshrc file must be a regular file to update shell integration safely.",
            ),
            Self::IoFailure => f.write_str(
                "The profile could not be saved. Check that Claudock's data folder is writable.",
            ),
            Self::UnsupportedKindChange => f.write_str(
                "Only a Console profile added through Claudock can switch between a Console API key and a Console account sign-in.",
            ),
            Self::NotEndpointProfile => f.write_str(
                "Only a third-party endpoint profile has an endpoint and a model to change.",
            ),
            Self::InvalidVertex => f.write_str(
                "Enter a valid Google Cloud project ID and Vertex region, such as my-project and us-east5.",
            ),
            Self::InvalidVertexAdc => {
                f.write_str("The Application Default Credentials path must be absolute.")
            }
            Self::Unsupported(msg) => f.write_str(msg),
            Self::Endpoint(e) => fmt::Display::fmt(e, f),
            Self::ApiKey(e) => fmt::Display::fmt(e, f),
            Self::EndpointKey(e) => fmt::Display::fmt(e, f),
        }
    }
}

impl std::error::Error for ManagementError {}

impl From<EndpointError> for ManagementError {
    fn from(value: EndpointError) -> Self {
        Self::Endpoint(value)
    }
}

impl From<APIKeyError> for ManagementError {
    fn from(value: APIKeyError) -> Self {
        Self::ApiKey(value)
    }
}

impl From<EndpointKeyError> for ManagementError {
    fn from(value: EndpointKeyError) -> Self {
        Self::EndpointKey(value)
    }
}

impl From<std::io::Error> for ManagementError {
    fn from(_: std::io::Error) -> Self {
        Self::IoFailure
    }
}

// ---------------------------------------------------------------------------
// Core profile models
// ---------------------------------------------------------------------------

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

fn deserialize_auth_kind<'de, D>(deserializer: D) -> Result<ProfileAuthKind, D::Error>
where
    D: Deserializer<'de>,
{
    Ok(Option::<ProfileAuthKind>::deserialize(deserializer)?.unwrap_or_default())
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
    pub fn new(
        base_url: &str,
        model: &str,
        behaves_as: Option<&str>,
    ) -> Result<Self, EndpointError> {
        let base_url = Self::validated_base_url(base_url)?;
        let model = Self::validated_model(model)?;
        let behaves_as = behaves_as.map(Self::validated_behaves_as).transpose()?;
        Ok(Self {
            base_url,
            model,
            behaves_as,
        })
    }

    pub fn is_one_million_tokens(&self) -> bool {
        self.model.ends_with("[1m]")
    }

    pub fn base_model(&self) -> &str {
        self.model.strip_suffix("[1m]").unwrap_or(&self.model)
    }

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

    pub fn validated_base_url(raw: &str) -> Result<String, EndpointError> {
        if raw.len() > 2048 || !raw.bytes().all(|b| (0x21..=0x7E).contains(&b)) {
            return Err(EndpointError::InvalidBaseURL);
        }
        let lower = raw.to_ascii_lowercase();
        if !lower.starts_with("https://") || raw.contains('?') || raw.contains('#') {
            return Err(EndpointError::InvalidBaseURL);
        }
        let authority = raw[8..].split('/').next().unwrap_or("");
        if authority.contains('@') {
            return Err(EndpointError::InvalidBaseURL);
        }
        // Check explicit `:port` range (including `:0`, `:443`, `:65536` which `Url::parse` might normalize or reject).
        let explicit_port = extract_explicit_port(authority)?;
        let mut parsed = reqwest::Url::parse(raw).map_err(|_| EndpointError::InvalidBaseURL)?;
        if parsed.scheme() != "https"
            || parsed.host_str().is_none_or(str::is_empty)
            || !parsed.username().is_empty()
            || parsed.password().is_some()
            || parsed.query().is_some()
            || parsed.fragment().is_some()
        {
            return Err(EndpointError::InvalidBaseURL);
        }
        if let Some(port) = parsed.port()
            && port == 0
        {
            return Err(EndpointError::InvalidBaseURL);
        }
        let host = parsed.host_str().unwrap().to_ascii_lowercase();
        let trimmed_path = parsed.path().trim_end_matches('/').to_owned();
        parsed
            .set_host(Some(&host))
            .map_err(|_| EndpointError::InvalidBaseURL)?;
        parsed.set_path(&trimmed_path);
        let mut normalized = parsed.to_string();
        if trimmed_path.is_empty() && normalized.ends_with('/') {
            normalized.pop();
        }
        // Preserve explicit `:443` just like Foundation `URLComponents` does when specified.
        if explicit_port == Some(443)
            && !normalized[8..]
                .split('/')
                .next()
                .unwrap_or("")
                .contains(":443")
        {
            let after_scheme = &normalized[8..];
            if let Some(slash) = after_scheme.find('/') {
                normalized = format!(
                    "https://{}:443{}",
                    &after_scheme[..slash],
                    &after_scheme[slash..]
                );
            } else {
                normalized.push_str(":443");
            }
        }
        Ok(normalized)
    }

    pub fn validated_model(raw: &str) -> Result<String, EndpointError> {
        static MODEL_RE: OnceLock<Regex> = OnceLock::new();
        let model_re = MODEL_RE
            .get_or_init(|| Regex::new(r"^[A-Za-z0-9._:/-]+(\[1m\])?$").expect("valid regex"));
        if raw.len() > 128 || !model_re.is_match(raw) {
            return Err(EndpointError::InvalidModel);
        }
        Ok(raw.to_owned())
    }

    pub fn validated_behaves_as(raw: &str) -> Result<String, EndpointError> {
        static BEHAVES_RE: OnceLock<Regex> = OnceLock::new();
        let behaves_re = BEHAVES_RE
            .get_or_init(|| Regex::new(r"^claude-[a-z0-9][a-z0-9.-]*$").expect("valid regex"));
        if raw.len() > 128 || !behaves_re.is_match(raw) {
            return Err(EndpointError::InvalidBehavesAs);
        }
        Ok(raw.to_owned())
    }

    pub fn is_valid_normalized(&self) -> bool {
        Self::validated_model(&self.model).is_ok()
            && self
                .behaves_as
                .as_deref()
                .is_none_or(|b| Self::validated_behaves_as(b).is_ok())
            && Self::validated_base_url(&self.base_url).is_ok_and(|norm| norm == self.base_url)
    }
}

fn extract_explicit_port(authority: &str) -> Result<Option<u16>, EndpointError> {
    let port_part = if let Some(rest) = authority.strip_prefix('[') {
        let end = rest.find(']').ok_or(EndpointError::InvalidBaseURL)?;
        rest[end + 1..].strip_prefix(':')
    } else {
        authority.rsplit_once(':').map(|(_, p)| p)
    };
    let Some(raw_port) = port_part else {
        return Ok(None);
    };
    if raw_port.is_empty() || !raw_port.bytes().all(|b| b.is_ascii_digit()) {
        return Err(EndpointError::InvalidBaseURL);
    }
    let port = raw_port
        .parse::<u16>()
        .map_err(|_| EndpointError::InvalidBaseURL)?;
    if port == 0 {
        return Err(EndpointError::InvalidBaseURL);
    }
    Ok(Some(port))
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct VertexConfiguration {
    pub project: String,
    pub region: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub adc: Option<String>,
}

impl VertexConfiguration {
    pub fn new(
        project: impl Into<String>,
        region: impl Into<String>,
        adc: Option<String>,
    ) -> Result<Self, ManagementError> {
        let cfg = Self {
            project: project.into(),
            region: region.into(),
            adc: adc.filter(|s| !s.is_empty()),
        };
        if !cfg.is_valid_project_region() {
            return Err(ManagementError::InvalidVertex);
        }
        if !cfg.is_valid_adc() {
            return Err(ManagementError::InvalidVertexAdc);
        }
        Ok(cfg)
    }

    fn is_valid_project_region(&self) -> bool {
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

    fn is_valid_adc(&self) -> bool {
        match &self.adc {
            None => true,
            Some(path) => path.len() <= 4096 && valid_path(path),
        }
    }

    pub fn is_valid(&self) -> bool {
        self.is_valid_project_region() && self.is_valid_adc()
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
    #[serde(
        default,
        rename = "authKind",
        skip_serializing_if = "is_subscription",
        deserialize_with = "deserialize_auth_kind"
    )]
    pub auth_kind: ProfileAuthKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub endpoint: Option<EndpointConfiguration>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vertex: Option<VertexConfiguration>,
    /// Preserves unknown fields written by newer or companion builds.
    #[serde(flatten, default, skip_serializing_if = "BTreeMap::is_empty")]
    pub extra: BTreeMap<String, serde_json::Value>,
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
            extra: BTreeMap::new(),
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

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct Registry {
    version: u32,
    profiles: Vec<Profile>,
    #[serde(default, rename = "suppressedCommands")]
    suppressed_commands: Vec<String>,
    #[serde(default, rename = "suppressedDirectories")]
    suppressed_directories: Vec<String>,
    #[serde(
        default,
        rename = "subscriptionOnlyMigration",
        skip_serializing_if = "Option::is_none"
    )]
    subscription_only_migration: Option<u32>,
    #[serde(flatten, default, skip_serializing_if = "BTreeMap::is_empty")]
    extra: BTreeMap<String, serde_json::Value>,
}

impl Registry {
    fn empty_main() -> Self {
        Self {
            version: 1,
            profiles: Vec::new(),
            suppressed_commands: Vec::new(),
            suppressed_directories: Vec::new(),
            subscription_only_migration: Some(1),
            extra: BTreeMap::new(),
        }
    }

    fn empty_codex() -> Self {
        Self {
            version: 1,
            profiles: Vec::new(),
            suppressed_commands: Vec::new(),
            suppressed_directories: Vec::new(),
            subscription_only_migration: None,
            extra: BTreeMap::new(),
        }
    }

    fn expected_main_version(&self) -> u32 {
        if self
            .profiles
            .iter()
            .any(|p| p.auth_kind == ProfileAuthKind::Vertex)
        {
            4
        } else if self.profiles.iter().any(|p| p.auth_kind.is_endpoint()) {
            3
        } else if self.profiles.iter().any(|p| p.auth_kind.is_console()) {
            2
        } else {
            1
        }
    }
}

struct RegistrySnapshot {
    main_path: PathBuf,
    codex_path: PathBuf,
    main_bytes: Option<Vec<u8>>,
    codex_bytes: Option<Vec<u8>>,
    main: Registry,
    codex: Registry,
    main_needs_write: bool,
    codex_dirty: bool,
}

impl RegistrySnapshot {
    fn read(base: &Path, home: &Path) -> Result<Self, ManagementError> {
        let main_path = if let Ok(path) = env::var("CLAUDOCK_REGISTRY")
            && !path.is_empty()
        {
            PathBuf::from(path)
        } else {
            base.join("profiles.json")
        };
        let codex_path = base.join("codex-profiles.json");

        let main_bytes = read_raw_registry_file(&main_path)?;
        let codex_bytes = read_raw_registry_file(&codex_path)?;

        let mut main_needs_write = false;
        let mut main = if let Some(ref data) = main_bytes {
            let reg: Registry =
                serde_json::from_slice(data).map_err(|_| ManagementError::InvalidManagedFiles)?;
            validate_registry(&reg, false)?;
            reg
        } else {
            main_needs_write = true;
            let discovered: Vec<Profile> = ProfileDiscovery::discover(home)
                .into_iter()
                .filter(accepts_discovered)
                .map(imported_profile)
                .collect();
            let mut reg = Registry::empty_main();
            reg.profiles = discovered;
            reg.profiles.sort_by(claude_profile_order);
            validate_registry(&reg, false)?;
            reg
        };

        let mut codex = if let Some(ref data) = codex_bytes {
            let reg: Registry =
                serde_json::from_slice(data).map_err(|_| ManagementError::InvalidManagedFiles)?;
            validate_registry(&reg, true)?;
            reg
        } else {
            Registry::empty_codex()
        };

        // Pending migrations (matching Swift `ProfileStore.currentState`).
        if main.subscription_only_migration.is_none() {
            reconcile_external_imports(&ProfileDiscovery::discover(home), &mut main);
            main.subscription_only_migration = Some(1);
            main_needs_write = true;
        }
        let legacy_vertex: Vec<Profile> = main
            .profiles
            .iter()
            .filter(|p| p.is_vertex)
            .cloned()
            .collect();
        if !legacy_vertex.is_empty() {
            for p in &legacy_vertex {
                suppress_profile(p, &mut main);
            }
            main.profiles.retain(|p| !p.is_vertex);
            main_needs_write = true;
        }
        let expected_ver = main.expected_main_version();
        if main.version != expected_ver {
            main.version = expected_ver;
            main_needs_write = true;
        }

        main.profiles.sort_by(claude_profile_order);
        codex.profiles.sort_by(claude_profile_order);
        validate_combined(&main, &codex)?;

        Ok(Self {
            main_path,
            codex_path,
            main_bytes,
            codex_bytes,
            main,
            codex,
            main_needs_write,
            codex_dirty: false,
        })
    }

    fn unchanged(&self) -> bool {
        let main_ok = read_raw_registry_file(&self.main_path)
            .ok()
            .is_some_and(|cur| cur == self.main_bytes);
        let codex_ok = read_raw_registry_file(&self.codex_path)
            .ok()
            .is_some_and(|cur| cur == self.codex_bytes);
        main_ok && codex_ok
    }

    fn combined_profiles(&self) -> Vec<Profile> {
        let mut all = self.main.profiles.clone();
        all.extend(self.codex.profiles.clone());
        all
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

    /// Reads `profiles.json` (v1–v4) and optional `codex-profiles.json` (v1) under a shared
    /// `.registry-lock` `flock`. If `profiles.json` is missing or needs migration, acquires the
    /// exclusive lock to bootstrap from shell discovery and write it atomically.
    pub fn load(home: impl AsRef<Path>) -> Result<Vec<Profile>, MonitorError> {
        let home = home.as_ref();
        let dir = Self::directory_checked(home)?;
        ensure_private_directory(&dir)?;
        let lock = open_registry_lock(&dir.join(".registry-lock"))?;
        lock_with_timeout(&lock, false, REGISTRY_LOCK_WAIT)?;

        let shared_res = RegistrySnapshot::read(&dir, home);
        let _ = lock.unlock();
        match shared_res {
            Ok(snap) if !snap.main_needs_write => Ok(snap.combined_profiles()),
            Ok(_) => Self::with_exclusive(
                home,
                None,
                false,
                |_| Ok(()),
                |snap| Ok(snap.combined_profiles()),
            )
            .map_err(management_to_monitor),
            Err(err) => Err(management_to_monitor(err)),
        }
    }

    /// Pure read-only load used by dry-run operations so zero files or locks are created on disk.
    pub(crate) fn load_readonly(home: impl AsRef<Path>) -> Result<Vec<Profile>, MonitorError> {
        let home = home.as_ref();
        let dir = Self::directory_checked(home)?;
        let snap = RegistrySnapshot::read(&dir, home).map_err(management_to_monitor)?;
        Ok(snap.combined_profiles())
    }

    /// Fast read-only emitter for zsh `precmd`/`preexec` hooks: no lock, no shell discovery,
    /// no file creation, no network.
    pub fn shell_profile_names(home: impl AsRef<Path>) -> Result<Vec<String>, ManagementError> {
        let path = Self::registry_path(home.as_ref());
        let Some(data) = read_raw_registry_file(&path)? else {
            return Ok(Vec::new());
        };
        let mut reg: Registry =
            serde_json::from_slice(&data).map_err(|_| ManagementError::InvalidManagedFiles)?;
        validate_registry(&reg, false)?;
        reg.profiles.sort_by(claude_profile_order);
        Ok(reg
            .profiles
            .into_iter()
            .filter(|p| {
                p.managed && !p.is_vertex && p.discovery_note.is_none() && p.command != "claude"
            })
            .map(|p| p.command)
            .collect())
    }

    /// Resolves a profile by exact `command` first, else unique display `name`.
    pub fn resolve(
        selector: &str,
        home: impl AsRef<Path>,
    ) -> Result<Option<Profile>, MonitorError> {
        let profiles = Self::load(home)?;
        if let Some(exact) = profiles.iter().find(|p| p.command == selector) {
            return Ok(Some(exact.clone()));
        }
        let matches: Vec<&Profile> = profiles.iter().filter(|p| p.name() == selector).collect();
        match matches.len() {
            0 => Ok(None),
            1 => Ok(Some(matches[0].clone())),
            _ => Err(MonitorError::Unsupported(format!(
                "More than one profile is named '{selector}'. Use its exact SELECTOR from 'claudock profile list'."
            ))),
        }
    }

    /// Merges newly discovered shell wrappers without reintroducing suppressed/removed profiles.
    pub fn import_shell_profiles(home: impl AsRef<Path>) -> Result<Vec<Profile>, ManagementError> {
        let home = home.as_ref();
        Self::with_exclusive(
            home,
            None,
            false,
            |_| Ok(()),
            |snap| {
                let discovered = ProfileDiscovery::discover(home);
                reconcile_external_imports(&discovered, &mut snap.main);
                for candidate in discovered {
                    if candidate.is_vertex || !accepts_discovered(&candidate) {
                        continue;
                    }
                    if snap.main.suppressed_commands.contains(&candidate.command)
                        || is_suppressed_directory(&candidate, &snap.main)
                        || snap
                            .main
                            .profiles
                            .iter()
                            .any(|p| p.command == candidate.command)
                        || snap
                            .main
                            .profiles
                            .iter()
                            .any(|p| same_credential_identity(p, &candidate))
                    {
                        continue;
                    }
                    snap.main.profiles.push(imported_profile(candidate));
                    snap.main_needs_write = true;
                }
                snap.main.profiles.sort_by(claude_profile_order);
                snap.main_needs_write = true;
                Ok(snap.combined_profiles())
            },
        )
    }

    pub fn add(
        name: &str,
        config_directory: Option<&str>,
        home: impl AsRef<Path>,
    ) -> Result<Profile, ManagementError> {
        Self::add_claude(
            name,
            config_directory,
            ProfileAuthKind::Subscription,
            None,
            None,
            home.as_ref(),
            |_| Ok(()),
        )
    }

    pub fn add_console_login_profile(
        name: &str,
        config_directory: Option<&str>,
        home: impl AsRef<Path>,
    ) -> Result<Profile, ManagementError> {
        Self::add_claude(
            name,
            config_directory,
            ProfileAuthKind::ConsoleLogin,
            None,
            None,
            home.as_ref(),
            |_| Ok(()),
        )
    }

    pub fn add_vertex_profile(
        name: &str,
        vertex: VertexConfiguration,
        config_directory: Option<&str>,
        home: impl AsRef<Path>,
    ) -> Result<Profile, ManagementError> {
        if !vertex.is_valid() {
            return Err(ManagementError::InvalidVertex);
        }
        Self::add_claude(
            name,
            config_directory,
            ProfileAuthKind::Vertex,
            None,
            Some(vertex),
            home.as_ref(),
            |_| Ok(()),
        )
    }

    /// Saves the Console API key before publishing the registry entry; rolls back both the
    /// account folder and a newly-created Keychain/file item on failure (keeping any pre-existing item).
    pub fn add_api_key_profile(
        name: &str,
        api_key: &ConsoleAPIKey,
        config_directory: Option<&str>,
        home: impl AsRef<Path>,
    ) -> Result<Profile, ManagementError> {
        let home_ref = home.as_ref();
        Self::add_api_key_profile_with(
            name,
            api_key,
            config_directory,
            home_ref,
            |p| APIKeyStore::is_saved(p, home_ref),
            |k, p| APIKeyStore::save(k, p, home_ref),
            |p| APIKeyStore::delete(p, home_ref),
        )
    }

    pub(crate) fn add_api_key_profile_with<IS, SV, DL>(
        name: &str,
        api_key: &ConsoleAPIKey,
        config_directory: Option<&str>,
        home: &Path,
        is_saved: IS,
        save: SV,
        delete: DL,
    ) -> Result<Profile, ManagementError>
    where
        IS: FnOnce(&Profile) -> Result<bool, APIKeyError>,
        SV: FnOnce(&ConsoleAPIKey, &Profile) -> Result<(), APIKeyError>,
        DL: FnOnce(&Profile),
    {
        let mut created: Option<Profile> = None;
        let res = Self::add_claude(
            name,
            config_directory,
            ProfileAuthKind::ApiKey,
            None,
            None,
            home,
            |profile| {
                if !is_saved(profile)? {
                    created = Some(profile.clone());
                }
                save(api_key, profile)?;
                Ok(())
            },
        );
        if res.is_err()
            && let Some(ref p) = created
        {
            delete(p);
        }
        res
    }

    /// Saves the endpoint key before publishing the registry entry; rolls back folder + newly-created key on failure.
    pub fn add_endpoint_profile(
        name: &str,
        endpoint: EndpointConfiguration,
        key: &EndpointAPIKey,
        home: impl AsRef<Path>,
    ) -> Result<Profile, ManagementError> {
        let home_ref = home.as_ref();
        let validated = EndpointConfiguration::new(
            &endpoint.base_url,
            &endpoint.model,
            endpoint.behaves_as.as_deref(),
        )?;
        let mut created: Option<Profile> = None;
        let res = Self::add_claude(
            name,
            None,
            ProfileAuthKind::Endpoint,
            Some(validated),
            None,
            home_ref,
            |profile| {
                if !EndpointKeyStore::is_saved(profile, home_ref)? {
                    created = Some(profile.clone());
                }
                EndpointKeyStore::save(key, profile, home_ref)?;
                Ok(())
            },
        );
        if res.is_err()
            && let Some(ref p) = created
        {
            EndpointKeyStore::delete(p, home_ref);
        }
        res
    }

    /// Adds a Codex profile to the companion `codex-profiles.json` registry (`accounts/<UUID>/codex`).
    pub fn add_codex_profile(
        name: &str,
        config_directory: Option<&str>,
        home: impl AsRef<Path>,
    ) -> Result<Profile, ManagementError> {
        let home = home.as_ref();
        let clean_name = validated_managed_name(name, false)?;
        let command = format!("codex-{clean_name}");
        let explicit_dir = config_directory.filter(|s| !s.is_empty());
        if let Some(dir) = explicit_dir {
            if !valid_path(dir) {
                return Err(ManagementError::InvalidDirectory);
            }
            let meta = fs::metadata(dir).map_err(|_| ManagementError::InvalidDirectory)?;
            if !meta.is_dir() {
                return Err(ManagementError::InvalidDirectory);
            }
        }
        let identifier = Uuid::new_v4().to_string().to_uppercase();
        let base = Self::directory_checked(home).map_err(|_| ManagementError::IoFailure)?;
        let account_parent = base.join("accounts").join(&identifier);
        let config_path = match explicit_dir {
            Some(dir) => dir.to_owned(),
            None => account_parent.join("codex").to_string_lossy().into_owned(),
        };
        let create_account = explicit_dir.is_none().then_some(account_parent.as_path());

        Self::with_exclusive(
            home,
            create_account,
            true,
            |_| Ok(()),
            |snap| {
                let all = snap.combined_profiles();
                if all
                    .iter()
                    .any(|p| p.name() == clean_name || p.command == command)
                {
                    return Err(ManagementError::DuplicateName);
                }
                let profile = Profile {
                    command: command.clone(),
                    config_directory: config_path.clone(),
                    is_vertex: false,
                    discovery_note: None,
                    registry_id: Some(identifier.clone()),
                    managed: true,
                    auth_kind: ProfileAuthKind::Codex,
                    endpoint: None,
                    vertex: None,
                    extra: BTreeMap::new(),
                };
                if all.iter().any(|p| same_credential_identity(p, &profile)) {
                    return Err(ManagementError::DuplicateDirectory);
                }
                if explicit_dir.is_none() && fs::symlink_metadata(&account_parent).is_ok() {
                    return Err(ManagementError::DirectoryExists);
                }
                snap.codex.profiles.push(profile.clone());
                snap.codex.profiles.sort_by(claude_profile_order);
                snap.codex_dirty = true;
                Ok(profile)
            },
        )
    }

    pub fn set_endpoint(
        endpoint: EndpointConfiguration,
        profile: &Profile,
        home: impl AsRef<Path>,
    ) -> Result<Profile, ManagementError> {
        if !profile.auth_kind.is_endpoint() || !profile.managed {
            return Err(ManagementError::NotEndpointProfile);
        }
        let validated = EndpointConfiguration::new(
            &endpoint.base_url,
            &endpoint.model,
            endpoint.behaves_as.as_deref(),
        )?;
        Self::with_exclusive(
            home.as_ref(),
            None,
            false,
            |_| Ok(()),
            |snap| {
                let idx = current_index(profile, &snap.main)?;
                let mut changed = snap.main.profiles[idx].clone();
                changed.endpoint = Some(validated.clone());
                snap.main.profiles[idx] = changed.clone();
                snap.main_needs_write = true;
                Ok(changed)
            },
        )
    }

    /// Switches a managed Console profile between `ApiKey` and `ConsoleLogin`.
    pub fn set_auth_kind<F>(
        kind: ProfileAuthKind,
        profile: &Profile,
        home: impl AsRef<Path>,
        before_publishing: F,
    ) -> Result<Profile, ManagementError>
    where
        F: FnOnce(&Profile) -> Result<(), ManagementError>,
    {
        if !kind.is_console() || !profile.auth_kind.is_console() || !profile.managed {
            return Err(ManagementError::UnsupportedKindChange);
        }
        Self::with_exclusive(home.as_ref(), None, false, before_publishing, |snap| {
            let idx = current_index(profile, &snap.main)?;
            let mut switched = snap.main.profiles[idx].clone();
            switched.auth_kind = kind;
            snap.main.profiles[idx] = switched.clone();
            snap.main_needs_write = true;
            Ok(switched)
        })
    }

    /// Renames a profile while preserving its UUID, config directory, and Keychain service.
    pub fn rename(
        profile: &Profile,
        to_name: &str,
        home: impl AsRef<Path>,
    ) -> Result<Profile, ManagementError> {
        require_editable(profile)?;
        let clean = validated_managed_name(to_name, false)?;
        let is_codex = profile.auth_kind == ProfileAuthKind::Codex;
        let command = if is_codex {
            format!("codex-{clean}")
        } else {
            format!("claude-{clean}")
        };
        if !valid_path(&profile.config_directory) || profile.discovery_note.is_some() {
            return Err(ManagementError::UnresolvedProfile);
        }
        Self::with_exclusive(
            home.as_ref(),
            None,
            false,
            |_| Ok(()),
            |snap| {
                let target = if is_codex {
                    &mut snap.codex
                } else {
                    &mut snap.main
                };
                let idx = current_index(profile, target)?;
                if command == profile.command {
                    return Ok(target.profiles[idx].clone());
                }
                if snap
                    .main
                    .profiles
                    .iter()
                    .chain(snap.codex.profiles.iter())
                    .any(|p| p.command == command || p.name() == clean)
                {
                    return Err(ManagementError::DuplicateName);
                }
                let target = if is_codex {
                    &mut snap.codex
                } else {
                    &mut snap.main
                };
                suppress_profile(profile, target);
                let mut renamed = target.profiles[idx].clone();
                renamed.command = command.clone();
                renamed.managed = true;
                target.profiles[idx] = renamed.clone();
                target.profiles.sort_by(claude_profile_order);
                if is_codex {
                    snap.codex_dirty = true;
                } else {
                    snap.main_needs_write = true;
                }
                Ok(renamed)
            },
        )
    }

    /// Removes only the registry entry and records tombstones; data and credentials are untouched.
    pub fn remove(profile: &Profile, home: impl AsRef<Path>) -> Result<(), ManagementError> {
        require_editable(profile)?;
        let is_codex = profile.auth_kind == ProfileAuthKind::Codex;
        Self::with_exclusive(
            home.as_ref(),
            None,
            false,
            |_| Ok(()),
            |snap| {
                let target = if is_codex {
                    &mut snap.codex
                } else {
                    &mut snap.main
                };
                let idx = current_index(profile, target)?;
                let removed = target.profiles.remove(idx);
                suppress_profile(&removed, target);
                if is_codex {
                    snap.codex_dirty = true;
                } else {
                    snap.main_needs_write = true;
                }
                Ok(())
            },
        )
    }

    fn add_claude<F>(
        name: &str,
        config_directory: Option<&str>,
        auth_kind: ProfileAuthKind,
        endpoint: Option<EndpointConfiguration>,
        vertex: Option<VertexConfiguration>,
        home: &Path,
        before_publishing: F,
    ) -> Result<Profile, ManagementError>
    where
        F: FnOnce(&Profile) -> Result<(), ManagementError>,
    {
        let clean_name = validated_managed_name(name, false)?;
        let command = format!("claude-{clean_name}");
        let explicit_dir = config_directory.filter(|s| !s.is_empty());
        if let Some(dir) = explicit_dir {
            if !valid_path(dir) {
                return Err(ManagementError::InvalidDirectory);
            }
            let meta = fs::metadata(dir).map_err(|_| ManagementError::InvalidDirectory)?;
            if !meta.is_dir() {
                return Err(ManagementError::InvalidDirectory);
            }
        }
        let settings_dir = match explicit_dir {
            Some(dir) => dir.to_owned(),
            None => home.join(".claude").to_string_lossy().into_owned(),
        };
        SubscriptionConfiguration::validate(&settings_dir)
            .map_err(|e| ManagementError::Unsupported(e.to_string()))?;

        let identifier = Uuid::new_v4().to_string().to_uppercase();
        let base = Self::directory_checked(home).map_err(|_| ManagementError::IoFailure)?;
        let account_parent = base.join("accounts").join(&identifier);
        let config_path = match explicit_dir {
            Some(dir) => dir.to_owned(),
            None => account_parent.join("claude").to_string_lossy().into_owned(),
        };
        let create_account = explicit_dir.is_none().then_some(account_parent.as_path());

        Self::with_exclusive(home, create_account, false, before_publishing, |snap| {
            let profile = Profile {
                command: command.clone(),
                config_directory: config_path.clone(),
                is_vertex: false,
                discovery_note: None,
                registry_id: Some(identifier.clone()),
                managed: true,
                auth_kind,
                endpoint: endpoint.clone(),
                vertex: vertex.clone(),
                extra: BTreeMap::new(),
            };
            if snap
                .main
                .profiles
                .iter()
                .chain(snap.codex.profiles.iter())
                .any(|p| p.command == command || p.name() == clean_name)
            {
                return Err(ManagementError::DuplicateName);
            }
            if snap
                .main
                .profiles
                .iter()
                .chain(snap.codex.profiles.iter())
                .any(|p| same_credential_identity(p, &profile))
            {
                return Err(ManagementError::DuplicateDirectory);
            }
            if explicit_dir.is_none() && fs::symlink_metadata(&account_parent).is_ok() {
                return Err(ManagementError::DirectoryExists);
            }
            snap.main.profiles.push(profile.clone());
            snap.main.profiles.sort_by(claude_profile_order);
            snap.main_needs_write = true;
            Ok(profile)
        })
    }

    fn with_exclusive<T, BP, OP>(
        home: &Path,
        create_account: Option<&Path>,
        codex_workspace: bool,
        before_publishing: BP,
        operation: OP,
    ) -> Result<T, ManagementError>
    where
        BP: FnOnce(&T) -> Result<(), ManagementError>,
        OP: FnOnce(&mut RegistrySnapshot) -> Result<T, ManagementError>,
    {
        let base = Self::directory_checked(home).map_err(|_| ManagementError::IoFailure)?;
        ensure_private_directory(&base).map_err(|_| ManagementError::InvalidManagedFiles)?;
        let lock = open_registry_lock(&base.join(".registry-lock"))
            .map_err(|_| ManagementError::InvalidManagedFiles)?;
        lock_with_timeout(&lock, true, REGISTRY_LOCK_WAIT).map_err(|_| ManagementError::Busy)?;

        let outcome = (|| -> Result<T, ManagementError> {
            let mut snap = RegistrySnapshot::read(&base, home)?;
            let result = operation(&mut snap)?;

            let main_data = if snap.main_needs_write {
                Some(serialize_registry(&mut snap.main, false)?)
            } else {
                None
            };
            let codex_data = if snap.codex_dirty {
                Some(serialize_registry(&mut snap.codex, true)?)
            } else {
                None
            };
            validate_combined(&snap.main, &snap.codex)?;
            if !snap.unchanged() {
                return Err(ManagementError::ConcurrentChange);
            }

            let mut workspace = match create_account {
                Some(parent) => Some(SharedProfileWorkspace::prepare(
                    parent,
                    home,
                    codex_workspace,
                )?),
                None => None,
            };

            before_publishing(&result)?;

            if let Some(ref ws) = workspace {
                ws.validate()?;
            }
            if !snap.unchanged() {
                return Err(ManagementError::ConcurrentChange);
            }

            if let Some(ref data) = main_data
                && snap.main_bytes.as_deref() != Some(data.as_slice())
            {
                atomic_write_registry(data, &snap.main_path)?;
            }
            if let Some(ref data) = codex_data
                && snap.codex_bytes.as_deref() != Some(data.as_slice())
            {
                atomic_write_registry(data, &snap.codex_path)?;
            }
            if let Some(ref mut ws) = workspace {
                ws.commit();
            }
            Ok(result)
        })();

        let _ = lock.unlock();
        outcome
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

/// Facade matching `Sources/UsageCore/ProfileManager.swift`.
pub struct ProfileManager;

impl ProfileManager {
    pub fn add(
        name: &str,
        config_directory: Option<&str>,
        home: impl AsRef<Path>,
    ) -> Result<Profile, ManagementError> {
        ProfileStore::add(name, config_directory, home)
    }

    pub fn add_api_key(
        name: &str,
        api_key: &ConsoleAPIKey,
        config_directory: Option<&str>,
        home: impl AsRef<Path>,
    ) -> Result<Profile, ManagementError> {
        ProfileStore::add_api_key_profile(name, api_key, config_directory, home)
    }

    pub fn add_console_login(
        name: &str,
        config_directory: Option<&str>,
        home: impl AsRef<Path>,
    ) -> Result<Profile, ManagementError> {
        ProfileStore::add_console_login_profile(name, config_directory, home)
    }

    pub fn add_endpoint(
        name: &str,
        endpoint: EndpointConfiguration,
        key: &EndpointAPIKey,
        home: impl AsRef<Path>,
    ) -> Result<Profile, ManagementError> {
        ProfileStore::add_endpoint_profile(name, endpoint, key, home)
    }

    pub fn add_vertex(
        name: &str,
        vertex: VertexConfiguration,
        config_directory: Option<&str>,
        home: impl AsRef<Path>,
    ) -> Result<Profile, ManagementError> {
        ProfileStore::add_vertex_profile(name, vertex, config_directory, home)
    }

    pub fn add_codex(
        name: &str,
        config_directory: Option<&str>,
        home: impl AsRef<Path>,
    ) -> Result<Profile, ManagementError> {
        ProfileStore::add_codex_profile(name, config_directory, home)
    }

    pub fn rename(
        profile: &Profile,
        to_name: &str,
        home: impl AsRef<Path>,
    ) -> Result<Profile, ManagementError> {
        ProfileStore::rename(profile, to_name, home)
    }

    pub fn remove(profile: &Profile, home: impl AsRef<Path>) -> Result<(), ManagementError> {
        ProfileStore::remove(profile, home)
    }

    pub fn set_auth_kind<F>(
        kind: ProfileAuthKind,
        profile: &Profile,
        home: impl AsRef<Path>,
        before_publishing: F,
    ) -> Result<Profile, ManagementError>
    where
        F: FnOnce(&Profile) -> Result<(), ManagementError>,
    {
        ProfileStore::set_auth_kind(kind, profile, home, before_publishing)
    }

    pub fn set_endpoint(
        endpoint: EndpointConfiguration,
        profile: &Profile,
        home: impl AsRef<Path>,
    ) -> Result<Profile, ManagementError> {
        ProfileStore::set_endpoint(endpoint, profile, home)
    }

    pub fn import_shell_profiles(home: impl AsRef<Path>) -> Result<Vec<Profile>, ManagementError> {
        ProfileStore::import_shell_profiles(home)
    }
}

// ---------------------------------------------------------------------------
// Service naming & helpers
// ---------------------------------------------------------------------------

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

fn management_to_monitor(err: ManagementError) -> MonitorError {
    match err {
        ManagementError::InvalidManagedFiles => MonitorError::InvalidResponse,
        ManagementError::Busy => MonitorError::Io("profile registry is busy".to_owned()),
        other => MonitorError::Io(other.to_string()),
    }
}

fn read_raw_registry_file(path: &Path) -> Result<Option<Vec<u8>>, ManagementError> {
    let file = match OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC)
        .open(path)
    {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            if fs::symlink_metadata(path).is_ok() {
                return Err(ManagementError::InvalidManagedFiles);
            }
            return Ok(None);
        }
        Err(_) => return Err(ManagementError::InvalidManagedFiles),
    };
    let meta = file
        .metadata()
        .map_err(|_| ManagementError::InvalidManagedFiles)?;
    if !meta.is_file()
        || meta.nlink() != 1
        || meta.uid() != unsafe { libc::geteuid() }
        || meta.len() > MAXIMUM_REGISTRY_BYTES
    {
        return Err(ManagementError::InvalidManagedFiles);
    }
    let mut data = Vec::with_capacity((meta.len() as usize).min(65_536));
    file.take(MAXIMUM_REGISTRY_BYTES + 1)
        .read_to_end(&mut data)
        .map_err(|_| ManagementError::InvalidManagedFiles)?;
    if data.len() as u64 > MAXIMUM_REGISTRY_BYTES {
        return Err(ManagementError::InvalidManagedFiles);
    }
    Ok(Some(data))
}

fn serialize_registry(registry: &mut Registry, codex: bool) -> Result<Vec<u8>, ManagementError> {
    if !codex {
        registry.version = registry.expected_main_version();
    } else {
        registry.version = 1;
    }
    validate_registry(registry, codex)?;
    // Round-trip via serde_json::Value so all object keys are alphabetically sorted.
    let val = serde_json::to_value(&*registry).map_err(|_| ManagementError::InvalidManagedFiles)?;
    let mut bytes =
        serde_json::to_vec_pretty(&val).map_err(|_| ManagementError::InvalidManagedFiles)?;
    bytes.push(b'\n');
    if bytes.len() as u64 > MAXIMUM_REGISTRY_BYTES {
        return Err(ManagementError::InvalidManagedFiles);
    }
    Ok(bytes)
}

fn atomic_write_registry(data: &[u8], destination: &Path) -> Result<(), ManagementError> {
    let dir = destination.parent().ok_or(ManagementError::IoFailure)?;
    let tmp = dir.join(format!(".profiles-{}.tmp", Uuid::new_v4()));
    let mut file = OpenOptions::new()
        .create_new(true)
        .write(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(&tmp)
        .map_err(|_| ManagementError::IoFailure)?;
    let write_res = (|| -> std::io::Result<()> {
        file.write_all(data)?;
        file.set_permissions(fs::Permissions::from_mode(0o600))?;
        file.sync_all()?;
        Ok(())
    })();
    drop(file);
    if write_res.is_err() {
        let _ = fs::remove_file(&tmp);
        return Err(ManagementError::IoFailure);
    }
    if fs::rename(&tmp, destination).is_err() {
        let _ = fs::remove_file(&tmp);
        return Err(ManagementError::IoFailure);
    }
    if let Ok(dir_fd) = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(dir)
    {
        let _ = dir_fd.sync_all();
    }
    Ok(())
}

fn imported_profile(mut profile: Profile) -> Profile {
    profile.registry_id = Some(Uuid::new_v4().to_string().to_uppercase());
    profile.managed = false;
    profile
}

fn accepts_discovered(profile: &Profile) -> bool {
    if profile.is_vertex {
        return false;
    }
    if profile.command == "claude" || profile.discovery_note.is_some() {
        return true;
    }
    SubscriptionConfiguration::validate(&profile.config_directory).is_ok()
}

fn reconcile_external_imports(discovered: &[Profile], state: &mut Registry) {
    let external: Vec<&Profile> = discovered.iter().filter(|p| p.is_vertex).collect();
    let removed: Vec<Profile> = state
        .profiles
        .iter()
        .filter(|stored| {
            !stored.managed
                && stored.command != "claude"
                && external.iter().any(|ext| {
                    ext.command == stored.command && ext.config_directory == stored.config_directory
                })
        })
        .cloned()
        .collect();
    if removed.is_empty() {
        return;
    }
    let ids: HashSet<String> = removed.iter().map(Profile::id).collect();
    for p in &removed {
        suppress_profile(p, state);
    }
    state.profiles.retain(|p| !ids.contains(&p.id()));
}

fn suppress_profile(profile: &Profile, state: &mut Registry) {
    if !state.suppressed_commands.contains(&profile.command) {
        state.suppressed_commands.push(profile.command.clone());
    }
    if !profile.config_directory.is_empty()
        && !state
            .suppressed_directories
            .contains(&profile.config_directory)
    {
        state
            .suppressed_directories
            .push(profile.config_directory.clone());
    }
    state.suppressed_commands.sort();
    state.suppressed_directories.sort();
}

fn is_suppressed_directory(profile: &Profile, state: &Registry) -> bool {
    if profile.is_vertex
        || profile.discovery_note.is_some()
        || !valid_path(&profile.config_directory)
    {
        return false;
    }
    let target_nfc: String = profile.config_directory.nfc().collect();
    state
        .suppressed_directories
        .iter()
        .any(|d| d.nfc().collect::<String>() == target_nfc)
}

fn same_credential_identity(first: &Profile, second: &Profile) -> bool {
    if first.is_vertex
        || second.is_vertex
        || first.discovery_note.is_some()
        || second.discovery_note.is_some()
        || !valid_path(&first.config_directory)
        || !valid_path(&second.config_directory)
    {
        return false;
    }
    if first.auth_kind == ProfileAuthKind::Codex || second.auth_kind == ProfileAuthKind::Codex {
        let a: String = first.config_directory.nfc().collect();
        let b: String = second.config_directory.nfc().collect();
        return a == b;
    }
    ProfileStore::service_name(first) == ProfileStore::service_name(second)
}

fn current_index(profile: &Profile, state: &Registry) -> Result<usize, ManagementError> {
    let idx = state
        .profiles
        .iter()
        .position(|p| p.id() == profile.id())
        .ok_or(ManagementError::MissingProfile)?;
    if state.profiles[idx] != *profile {
        return Err(ManagementError::MissingProfile);
    }
    Ok(idx)
}

fn validate_combined(main: &Registry, codex: &Registry) -> Result<(), ManagementError> {
    let mut ids = HashSet::new();
    for p in main.profiles.iter().chain(codex.profiles.iter()) {
        if !ids.insert(p.id()) {
            return Err(ManagementError::InvalidManagedFiles);
        }
    }
    Ok(())
}

fn validate_registry(registry: &Registry, codex: bool) -> Result<(), ManagementError> {
    if registry.version == 0
        || registry.version > 4
        || (codex && registry.version != 1)
        || registry.profiles.len() > 1_000
        || registry.suppressed_commands.len() > 10_000
        || registry.suppressed_directories.len() > 10_000
    {
        return Err(ManagementError::InvalidManagedFiles);
    }

    let mut ids = HashSet::with_capacity(registry.profiles.len());
    let mut commands = HashSet::with_capacity(registry.profiles.len());
    let mut default_count = 0usize;

    for profile in &registry.profiles {
        let Some(id) = profile.registry_id.as_deref() else {
            return Err(ManagementError::InvalidManagedFiles);
        };
        if Uuid::parse_str(id).is_err() || !ids.insert(id) || !commands.insert(&profile.command) {
            return Err(ManagementError::InvalidManagedFiles);
        }
        if profile.command == "claude" {
            if codex {
                return Err(ManagementError::InvalidManagedFiles);
            }
            default_count += 1;
        } else if !valid_command(&profile.command, codex) {
            return Err(ManagementError::InvalidManagedFiles);
        }
        let has_valid_dir = valid_path(&profile.config_directory)
            || (profile.config_directory.is_empty() && profile.discovery_note.is_some());
        if !has_valid_dir {
            return Err(ManagementError::InvalidManagedFiles);
        }
        if codex {
            if profile.auth_kind != ProfileAuthKind::Codex {
                return Err(ManagementError::InvalidManagedFiles);
            }
        } else if profile.auth_kind == ProfileAuthKind::Codex {
            return Err(ManagementError::InvalidManagedFiles);
        }
        if profile.auth_kind != ProfileAuthKind::Subscription && !profile.managed {
            return Err(ManagementError::InvalidManagedFiles);
        }
        if (profile.auth_kind == ProfileAuthKind::Endpoint) != profile.endpoint.is_some() {
            return Err(ManagementError::InvalidManagedFiles);
        }
        if let Some(ep) = &profile.endpoint
            && !ep.is_valid_normalized()
        {
            return Err(ManagementError::InvalidManagedFiles);
        }
        if (profile.auth_kind == ProfileAuthKind::Vertex) != profile.vertex.is_some() {
            return Err(ManagementError::InvalidManagedFiles);
        }
        if let Some(vx) = &profile.vertex
            && !vx.is_valid()
        {
            return Err(ManagementError::InvalidManagedFiles);
        }
        if profile.managed {
            let name = profile.name();
            if profile.command == "claude"
                || profile.is_vertex
                || profile.discovery_note.is_some()
                || validated_managed_name(&name, true).is_err()
            {
                return Err(ManagementError::InvalidManagedFiles);
            }
        }
    }

    if (!codex && default_count != 1) || (codex && default_count != 0) {
        return Err(ManagementError::InvalidManagedFiles);
    }

    let mut suppressed_cmds = HashSet::with_capacity(registry.suppressed_commands.len());
    for cmd in &registry.suppressed_commands {
        if cmd == "claude" || !valid_command(cmd, codex) || !suppressed_cmds.insert(cmd) {
            return Err(ManagementError::InvalidManagedFiles);
        }
    }

    let mut suppressed_dirs = HashSet::with_capacity(registry.suppressed_directories.len());
    for dir in &registry.suppressed_directories {
        if !valid_path(dir) || !suppressed_dirs.insert(dir) {
            return Err(ManagementError::InvalidManagedFiles);
        }
    }

    Ok(())
}

fn require_editable(profile: &Profile) -> Result<(), ManagementError> {
    if profile.command == "claude" || profile.is_vertex {
        return Err(ManagementError::ProtectedProfile);
    }
    let codex = profile.auth_kind == ProfileAuthKind::Codex;
    if !valid_command(&profile.command, codex) {
        return Err(ManagementError::InvalidName);
    }
    Ok(())
}

pub fn validated_managed_name(
    name: &str,
    allow_legacy_auto: bool,
) -> Result<String, ManagementError> {
    if name.eq_ignore_ascii_case("default") {
        return Err(ManagementError::ReservedName);
    }
    if !allow_legacy_auto && name.eq_ignore_ascii_case("auto") {
        return Err(ManagementError::ReservedName);
    }
    static NAME_RE: OnceLock<Regex> = OnceLock::new();
    let re =
        NAME_RE.get_or_init(|| Regex::new(r"^[a-zA-Z0-9][a-zA-Z0-9_-]{0,39}$").expect("regex"));
    if !re.is_match(name) {
        return Err(ManagementError::InvalidName);
    }
    Ok(name.to_owned())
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

fn lock_with_timeout(file: &File, exclusive: bool, wait: Duration) -> Result<(), MonitorError> {
    let deadline = Instant::now() + wait;
    loop {
        let res = if exclusive {
            FileExt::try_lock_exclusive(file)
        } else {
            FileExt::try_lock_shared(file)
        };
        match res {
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

pub(crate) fn claude_profile_order(a: &Profile, b: &Profile) -> Ordering {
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

    #[test]
    fn endpoint_validation_normalizes_and_rejects_bad_inputs() {
        let ep = EndpointConfiguration::new(
            "HTTPS://API.DeepSeek.COM/anthropic///",
            "deepseek-flash[1m]",
            Some("claude-sonnet-4-6"),
        )
        .unwrap();
        assert_eq!(ep.base_url, "https://api.deepseek.com/anthropic");
        assert!(ep.is_one_million_tokens());
        assert_eq!(ep.base_model(), "deepseek-flash");
        assert_eq!(ep.host(), "api.deepseek.com");
        assert!(ep.is_valid_normalized());

        let ep_port =
            EndpointConfiguration::new("https://PROXY.local:8443/", "my-model", None).unwrap();
        assert_eq!(ep_port.base_url, "https://proxy.local:8443");
        assert_eq!(ep_port.host(), "proxy.local:8443");

        assert_eq!(
            EndpointConfiguration::validated_base_url("http://example.com"),
            Err(EndpointError::InvalidBaseURL)
        );
        assert_eq!(
            EndpointConfiguration::validated_base_url("https://user:pass@example.com"),
            Err(EndpointError::InvalidBaseURL)
        );
        assert_eq!(
            EndpointConfiguration::validated_base_url("https://example.com?q=1"),
            Err(EndpointError::InvalidBaseURL)
        );
        assert_eq!(
            EndpointConfiguration::validated_base_url("https://example.com#frag"),
            Err(EndpointError::InvalidBaseURL)
        );
        assert_eq!(
            EndpointConfiguration::validated_behaves_as("sonnet"),
            Err(EndpointError::InvalidBehavesAs)
        );
    }

    #[test]
    fn full_crud_versioning_unknown_fields_tombstones_and_codex() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path();
        fs::set_permissions(home, fs::Permissions::from_mode(0o700)).unwrap();

        // Write initial v1 registry with unknown fields on both registry and default profile.
        let claudock = home.join("Library/Application Support/Claudock");
        fs::create_dir_all(&claudock).unwrap();
        fs::set_permissions(&claudock, fs::Permissions::from_mode(0o700)).unwrap();
        let default_id = Uuid::new_v4().to_string().to_uppercase();
        let initial = serde_json::json!({
            "version": 1,
            "futureRegistryField": {"keep": 42},
            "subscriptionOnlyMigration": 1,
            "suppressedCommands": [],
            "suppressedDirectories": [],
            "profiles": [
                {
                    "command": "claude",
                    "configDirectory": home.join(".claude").to_string_lossy(),
                    "isVertex": false,
                    "managed": false,
                    "registryID": default_id,
                    "futureProfileField": "preserved"
                }
            ]
        });
        fs::write(
            claudock.join("profiles.json"),
            serde_json::to_vec_pretty(&initial).unwrap(),
        )
        .unwrap();

        // Add subscription -> stays version 1.
        let sub = ProfileManager::add("work", None, home).unwrap();
        assert_eq!(sub.command, "claude-work");
        assert!(
            Path::new(&sub.config_directory)
                .join("projects")
                .is_symlink()
        );
        let raw_v1: serde_json::Value =
            serde_json::from_slice(&fs::read(claudock.join("profiles.json")).unwrap()).unwrap();
        assert_eq!(raw_v1["version"], 1);
        assert_eq!(raw_v1["futureRegistryField"]["keep"], 42);
        assert_eq!(raw_v1["profiles"][0]["futureProfileField"], "preserved");

        // Reserved names refused.
        assert_eq!(
            ProfileManager::add("default", None, home),
            Err(ManagementError::ReservedName)
        );
        assert_eq!(
            ProfileManager::add("auto", None, home),
            Err(ManagementError::ReservedName)
        );

        // Add consoleLogin -> bumps to version 2.
        let con = ProfileManager::add_console_login("console", None, home).unwrap();
        let raw_v2: serde_json::Value =
            serde_json::from_slice(&fs::read(claudock.join("profiles.json")).unwrap()).unwrap();
        assert_eq!(raw_v2["version"], 2);

        // Switch consoleLogin -> apiKey via set_auth_kind.
        let switched =
            ProfileManager::set_auth_kind(ProfileAuthKind::ApiKey, &con, home, |_| Ok(())).unwrap();
        assert_eq!(switched.auth_kind, ProfileAuthKind::ApiKey);

        // Add vertex -> bumps to version 4.
        let vx = ProfileManager::add_vertex(
            "gcp",
            VertexConfiguration::new("my-gcp-project", "us-east5", None).unwrap(),
            None,
            home,
        )
        .unwrap();
        let raw_v4: serde_json::Value =
            serde_json::from_slice(&fs::read(claudock.join("profiles.json")).unwrap()).unwrap();
        assert_eq!(raw_v4["version"], 4);

        // Add codex -> writes companion codex-profiles.json (version 1).
        let cx = ProfileManager::add_codex("ops", None, home).unwrap();
        assert_eq!(cx.command, "codex-ops");
        assert!(Path::new(&cx.config_directory).is_dir());
        assert!(!Path::new(&cx.config_directory).join("projects").exists());
        let raw_cx: serde_json::Value =
            serde_json::from_slice(&fs::read(claudock.join("codex-profiles.json")).unwrap())
                .unwrap();
        assert_eq!(raw_cx["version"], 1);

        // Rename keeps UUID, dir, and service; records tombstone for old command.
        let orig_svc = ProfileStore::service_name(&sub);
        let renamed = ProfileManager::rename(&sub, "studio", home).unwrap();
        assert_eq!(renamed.registry_id, sub.registry_id);
        assert_eq!(renamed.config_directory, sub.config_directory);
        assert_eq!(ProfileStore::service_name(&renamed), orig_svc);

        // Remove records tombstones and preserves data directory.
        ProfileManager::remove(&vx, home).unwrap();
        assert!(Path::new(&vx.config_directory).is_dir());
        let raw_after_rm: serde_json::Value =
            serde_json::from_slice(&fs::read(claudock.join("profiles.json")).unwrap()).unwrap();
        // Without vertex, version drops back to 2 (console apiKey still present).
        assert_eq!(raw_after_rm["version"], 2);
        assert!(
            raw_after_rm["suppressedCommands"]
                .as_array()
                .unwrap()
                .iter()
                .any(|v| v == "claude-gcp")
        );

        // Verify shell_profile_names returns managed claude-* commands only.
        let names = ProfileStore::shell_profile_names(home).unwrap();
        assert_eq!(names, vec!["claude-console", "claude-studio"]);
    }

    #[test]
    fn add_api_key_rolls_back_folder_and_new_key_on_save_failure() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path();
        fs::set_permissions(home, fs::Permissions::from_mode(0o700)).unwrap();

        let key = ConsoleAPIKey::parse("sk-ant-api03-test_rollback_123").unwrap();
        let deleted = std::cell::RefCell::new(Vec::<String>::new());
        let err = ProfileStore::add_api_key_profile_with(
            "failkey",
            &key,
            None,
            home,
            |_| Ok(false),
            |_, _| Err(APIKeyError::KeychainWriteFailed),
            |p| deleted.borrow_mut().push(p.command.clone()),
        )
        .unwrap_err();
        assert_eq!(
            err,
            ManagementError::ApiKey(APIKeyError::KeychainWriteFailed)
        );
        assert_eq!(deleted.borrow().as_slice(), &["claude-failkey"]);

        // No orphaned account folders remain under accounts/.
        let accounts_dir = ProfileStore::directory(home).join("accounts");
        if accounts_dir.exists() {
            assert_eq!(fs::read_dir(&accounts_dir).unwrap().count(), 0);
        }
    }
}
