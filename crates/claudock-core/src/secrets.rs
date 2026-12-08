use crate::credentials::CREDENTIAL_SIZE_LIMIT;
#[cfg(target_os = "macos")]
use crate::profile::hex_lower;
use crate::profile::{Profile, ProfileAuthKind, ProfileStore, valid_path};
use crate::shell_quote;
use fs2::FileExt;
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;
use std::env;
use std::fmt;
use std::fs::{self, OpenOptions};
use std::io::{Read, Write};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
#[cfg(target_os = "macos")]
use std::process::{Command, Stdio};
use std::sync::{Mutex, OnceLock};
use std::thread;
use std::time::{Duration, Instant};
use uuid::Uuid;

const MAXIMUM_CLAUDE_STATE_BYTES: u64 = 10_485_760;
const ORGANIZATION_LIMIT: usize = 80;
const SECRET_LOCK_WAIT: Duration = Duration::from_secs(5);

static KEYCHAIN_WRITE_LOCK: OnceLock<Mutex<()>> = OnceLock::new();

fn keychain_write_lock() -> &'static Mutex<()> {
    KEYCHAIN_WRITE_LOCK.get_or_init(|| Mutex::new(()))
}

// ---------------------------------------------------------------------------
// Console API Key (`Sources/UsageCore/APIKey.swift`)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum APIKeyError {
    InvalidKey,
    OAuthToken,
    AdminKey,
    NotAnAPIKey,
    UnsupportedProfile,
    InvalidStoredKey,
    KeychainUnavailable,
    KeychainWriteFailed,
}

impl APIKeyError {
    pub fn code(&self) -> &'static str {
        match self {
            Self::InvalidKey => "invalid_key",
            Self::OAuthToken => "oauth_token",
            Self::AdminKey => "admin_key",
            Self::NotAnAPIKey => "not_an_api_key",
            Self::UnsupportedProfile => "unsupported_profile",
            Self::InvalidStoredKey => "invalid_stored_key",
            Self::KeychainUnavailable => "keychain_unavailable",
            Self::KeychainWriteFailed => "keychain_write_failed",
        }
    }
}

impl fmt::Display for APIKeyError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidKey => f.write_str(
                "Enter a Console API key that starts with sk-ant- (for example sk-ant-api03-… or sk-ant-usr-…), or one complete export ANTHROPIC_API_KEY assignment. Do not include other commands.",
            ),
            Self::OAuthToken => f.write_str(
                "This is a subscription OAuth token, not a Console API key. Create a standard key in the Claude Console.",
            ),
            Self::AdminKey => f.write_str(
                "Admin API keys cannot run Claude Code; create a standard key in the Console.",
            ),
            Self::NotAnAPIKey => f.write_str(
                "This is a Claude session credential, not a Console API key. Create an API key in the Claude Console.",
            ),
            Self::UnsupportedProfile => {
                f.write_str("Only profiles added with a Console API key can store one.")
            }
            Self::InvalidStoredKey => {
                f.write_str("The saved Console API key is unreadable. Replace it with a new key.")
            }
            Self::KeychainUnavailable => f.write_str(
                "The Console API key's Keychain item is unavailable. Unlock your Mac and try again.",
            ),
            Self::KeychainWriteFailed => {
                f.write_str("The Console API key could not be saved and verified in Keychain.")
            }
        }
    }
}

impl std::error::Error for APIKeyError {}

/// A validated Claude Console API key. Debug/Display never leak its value.
#[derive(Clone, PartialEq, Eq)]
pub struct ConsoleAPIKey {
    value: String,
}

impl fmt::Debug for ConsoleAPIKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Console API key")
    }
}

impl fmt::Display for ConsoleAPIKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Console API key")
    }
}

impl ConsoleAPIKey {
    /// Parses pasted or piped text as data: a raw `sk-ant-<type>-...` key or one complete
    /// `export ANTHROPIC_API_KEY=...` assignment, optionally quoted. Nothing is executed.
    pub fn parse(raw: &str) -> Result<Self, APIKeyError> {
        if raw.len() > 4096 {
            return Err(APIKeyError::InvalidKey);
        }
        let mut key = raw.trim();
        static EXPORT_RE: OnceLock<Regex> = OnceLock::new();
        let export_re = EXPORT_RE
            .get_or_init(|| Regex::new(r"^export[ \t]+ANTHROPIC_API_KEY=").expect("valid regex"));
        if let Some(m) = export_re.find(key) {
            key = &key[m.end()..];
            if let Some(quote) = key.as_bytes().first().copied()
                && (quote == b'\'' || quote == b'"')
            {
                if key.len() < 2 || key.as_bytes().last().copied() != Some(quote) {
                    return Err(APIKeyError::InvalidKey);
                }
                key = &key[1..key.len() - 1];
            }
        }
        if let Some(err) = Self::rejection(key) {
            return Err(err);
        }
        Ok(Self {
            value: key.to_owned(),
        })
    }

    pub(crate) fn stored(value: &str) -> Option<Self> {
        Self::rejection(value).is_none().then(|| Self {
            value: value.to_owned(),
        })
    }

    pub fn secret_value(&self) -> &str {
        &self.value
    }

    fn rejection(key: &str) -> Option<APIKeyError> {
        static OAUTH_RE: OnceLock<Regex> = OnceLock::new();
        static ADMIN_RE: OnceLock<Regex> = OnceLock::new();
        static SESSION_RE: OnceLock<Regex> = OnceLock::new();
        static SHAPE_RE: OnceLock<Regex> = OnceLock::new();

        let oauth_re = OAUTH_RE
            .get_or_init(|| Regex::new(r"^sk-ant-(?:oat|ort)[0-9]{0,4}-").expect("valid regex"));
        if oauth_re.is_match(key) {
            return Some(APIKeyError::OAuthToken);
        }
        let admin_re =
            ADMIN_RE.get_or_init(|| Regex::new(r"^sk-ant-admin[0-9]{0,4}-").expect("valid regex"));
        if admin_re.is_match(key) {
            return Some(APIKeyError::AdminKey);
        }
        let session_re = SESSION_RE.get_or_init(|| {
            Regex::new(r"^sk-ant-(?:sid|si|cc|ccsr)[0-9]{0,4}-").expect("valid regex")
        });
        if session_re.is_match(key) {
            return Some(APIKeyError::NotAnAPIKey);
        }
        let shape_re = SHAPE_RE.get_or_init(|| {
            Regex::new(r"^sk-ant-[a-z]+[0-9]{0,4}-[A-Za-z0-9_-]+$").expect("valid regex")
        });
        if key.len() <= 512 && shape_re.is_match(key) {
            None
        } else {
            Some(APIKeyError::InvalidKey)
        }
    }
}

pub struct APIKeyStore;

impl APIKeyStore {
    pub fn service_name(profile: &Profile) -> String {
        ProfileStore::namespaced_service("Claudock-apikey-", profile)
    }

    pub fn validate_profile(profile: &Profile) -> Result<(), APIKeyError> {
        if profile.auth_kind == ProfileAuthKind::ApiKey
            && profile.managed
            && !profile.is_vertex
            && profile.discovery_note.is_none()
            && profile.config_directory.starts_with('/')
            && !profile.config_directory.as_bytes().contains(&0)
        {
            Ok(())
        } else {
            Err(APIKeyError::UnsupportedProfile)
        }
    }

    pub fn read(
        profile: &Profile,
        home: impl AsRef<Path>,
    ) -> Result<Option<ConsoleAPIKey>, APIKeyError> {
        Self::validate_profile(profile)?;
        let service = Self::service_name(profile);
        let backend =
            resolve_secret_backend(home.as_ref()).map_err(|_| APIKeyError::KeychainUnavailable)?;
        let Some(raw) = backend
            .read(&service)
            .map_err(|_| APIKeyError::KeychainUnavailable)?
        else {
            return Ok(None);
        };
        Self::decode(&raw).map(Some)
    }

    pub fn environment_key(
        profile: &Profile,
        home: impl AsRef<Path>,
    ) -> Result<Option<String>, APIKeyError> {
        Ok(Self::read(profile, home)?.map(|k| k.value))
    }

    /// Attribute-only lookup: never reads the secret value.
    pub fn is_saved(profile: &Profile, home: impl AsRef<Path>) -> Result<bool, APIKeyError> {
        Self::validate_profile(profile)?;
        let service = Self::service_name(profile);
        let backend =
            resolve_secret_backend(home.as_ref()).map_err(|_| APIKeyError::KeychainUnavailable)?;
        backend
            .exists(&service)
            .map_err(|_| APIKeyError::KeychainUnavailable)
    }

    /// Saves through `/usr/bin/security -i` (macOS) or private file store, then reads back to verify.
    pub fn save(
        key: &ConsoleAPIKey,
        profile: &Profile,
        home: impl AsRef<Path>,
    ) -> Result<(), APIKeyError> {
        Self::validate_profile(profile)?;
        let service = Self::service_name(profile);
        static SVC_RE: OnceLock<Regex> = OnceLock::new();
        let svc_re = SVC_RE
            .get_or_init(|| Regex::new(r"^Claudock-apikey-[a-f0-9]{64}$").expect("valid regex"));
        if !svc_re.is_match(&service) {
            return Err(APIKeyError::KeychainWriteFailed);
        }
        let backend =
            resolve_secret_backend(home.as_ref()).map_err(|_| APIKeyError::KeychainWriteFailed)?;
        let _guard = keychain_write_lock()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        backend
            .write(&service, key.value.as_bytes())
            .map_err(|_| APIKeyError::KeychainWriteFailed)?;
        let readback = backend
            .read(&service)
            .map_err(|_| APIKeyError::KeychainWriteFailed)?
            .ok_or(APIKeyError::KeychainWriteFailed)?;
        let verified = Self::decode(&readback).map_err(|_| APIKeyError::KeychainWriteFailed)?;
        if verified != *key {
            return Err(APIKeyError::KeychainWriteFailed);
        }
        Ok(())
    }

    /// Best-effort rollback helper for undoing an item created by a failed add.
    pub fn delete(profile: &Profile, home: impl AsRef<Path>) {
        if Self::validate_profile(profile).is_err() {
            return;
        }
        let service = Self::service_name(profile);
        if let Ok(backend) = resolve_secret_backend(home.as_ref()) {
            let _ = backend.delete(&service);
        }
    }

    pub fn decode(data: &[u8]) -> Result<ConsoleAPIKey, APIKeyError> {
        let stored = data.strip_suffix(b"\n").unwrap_or(data);
        let text = std::str::from_utf8(stored).map_err(|_| APIKeyError::InvalidStoredKey)?;
        ConsoleAPIKey::stored(text).ok_or(APIKeyError::InvalidStoredKey)
    }

    #[cfg(target_os = "macos")]
    pub fn security_write_command(
        data: &[u8],
        account: &str,
        service: &str,
        keychain_path: Option<&Path>,
    ) -> Result<Vec<u8>, APIKeyError> {
        static ACC_RE: OnceLock<Regex> = OnceLock::new();
        static SVC_RE: OnceLock<Regex> = OnceLock::new();
        let acc_re = ACC_RE.get_or_init(|| Regex::new(r"^[a-zA-Z0-9._-]+$").expect("valid regex"));
        let svc_re = SVC_RE
            .get_or_init(|| Regex::new(r"^Claudock-apikey-[a-f0-9]{64}$").expect("valid regex"));
        if !acc_re.is_match(account) || !svc_re.is_match(service) {
            return Err(APIKeyError::KeychainWriteFailed);
        }
        build_bounded_hex_command(data, account, service, keychain_path)
            .ok_or(APIKeyError::KeychainWriteFailed)
    }
}

// ---------------------------------------------------------------------------
// Endpoint API Key (`Sources/UsageCore/Endpoint.swift` + `EndpointKeyStore.swift`)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EndpointKeyError {
    InvalidKey,
    AnthropicKey,
    UnsupportedProfile,
    InvalidStoredKey,
    KeychainUnavailable,
    KeychainWriteFailed,
}

impl EndpointKeyError {
    pub fn code(&self) -> &'static str {
        match self {
            Self::InvalidKey => "invalid_key",
            Self::AnthropicKey => "anthropic_key",
            Self::UnsupportedProfile => "unsupported_profile",
            Self::InvalidStoredKey => "invalid_stored_key",
            Self::KeychainUnavailable => "keychain_unavailable",
            Self::KeychainWriteFailed => "keychain_write_failed",
        }
    }
}

impl fmt::Display for EndpointKeyError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidKey => f.write_str(
                "Enter the endpoint's API key: one value of printable characters without spaces or quotes, at most 512, or one export NAME=value line. Do not include other lines or commands.",
            ),
            Self::AnthropicKey => f.write_str(
                "This is an Anthropic key (sk-ant-…). Claudock never sends an Anthropic credential to a third-party endpoint; use the key the endpoint's provider gave you.",
            ),
            Self::UnsupportedProfile => {
                f.write_str("Only third-party endpoint profiles added through Claudock keep an endpoint key.")
            }
            Self::InvalidStoredKey => f.write_str(
                "The saved endpoint key is unreadable. Replace it with: claudock profile set-key NAME",
            ),
            Self::KeychainUnavailable => f.write_str(
                "The endpoint key's Keychain item is unavailable. Unlock your Mac and try again.",
            ),
            Self::KeychainWriteFailed => {
                f.write_str("The endpoint key could not be saved and verified in Keychain.")
            }
        }
    }
}

impl std::error::Error for EndpointKeyError {}

/// A third-party endpoint's API key. Debug/Display never include its value.
#[derive(Clone, PartialEq, Eq)]
pub struct EndpointAPIKey {
    value: String,
}

impl fmt::Debug for EndpointAPIKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Endpoint API key")
    }
}

impl fmt::Display for EndpointAPIKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Endpoint API key")
    }
}

impl EndpointAPIKey {
    pub fn parse(raw: &str) -> Result<Self, EndpointKeyError> {
        if raw.len() > 4096 {
            return Err(EndpointKeyError::InvalidKey);
        }
        let mut key = raw.trim();
        static ASSIGN_RE: OnceLock<Regex> = OnceLock::new();
        static EXPORT_PREFIX_RE: OnceLock<Regex> = OnceLock::new();
        let assign_re = ASSIGN_RE.get_or_init(|| {
            Regex::new(r"^(?:export[ \t]+)?[A-Za-z_][A-Za-z0-9_]*=").expect("valid regex")
        });
        let export_prefix_re =
            EXPORT_PREFIX_RE.get_or_init(|| Regex::new(r"^export[ \t]").expect("valid regex"));

        if let Some(m) = assign_re.find(key) {
            let after = &key[m.end()..];
            if export_prefix_re.is_match(key) || !after.starts_with('=') {
                key = after;
                if let Some(quote) = key.as_bytes().first().copied()
                    && (quote == b'\'' || quote == b'"')
                {
                    if key.len() < 2 || key.as_bytes().last().copied() != Some(quote) {
                        return Err(EndpointKeyError::InvalidKey);
                    }
                    key = &key[1..key.len() - 1];
                }
            }
        }
        if let Some(err) = Self::rejection(key) {
            return Err(err);
        }
        Ok(Self {
            value: key.to_owned(),
        })
    }

    pub(crate) fn stored(value: &str) -> Option<Self> {
        Self::rejection(value).is_none().then(|| Self {
            value: value.to_owned(),
        })
    }

    pub fn secret_value(&self) -> &str {
        &self.value
    }

    fn rejection(key: &str) -> Option<EndpointKeyError> {
        if key.to_ascii_lowercase().starts_with("sk-ant-") {
            return Some(EndpointKeyError::AnthropicKey);
        }
        if key.is_empty()
            || key.len() > 512
            || !key.bytes().all(|b| (0x21..=0x7E).contains(&b))
            || matches!(key.as_bytes().first(), Some(b'\'' | b'"'))
            || matches!(key.as_bytes().last(), Some(b'\'' | b'"'))
        {
            return Some(EndpointKeyError::InvalidKey);
        }
        None
    }
}

pub struct EndpointKeyStore;

impl EndpointKeyStore {
    pub fn service_name(profile: &Profile) -> String {
        ProfileStore::namespaced_service("Claudock-endpointkey-", profile)
    }

    pub fn validate_profile(profile: &Profile) -> Result<(), EndpointKeyError> {
        if profile.auth_kind == ProfileAuthKind::Endpoint
            && profile.endpoint.is_some()
            && profile.managed
            && !profile.is_vertex
            && profile.discovery_note.is_none()
            && profile.config_directory.starts_with('/')
            && !profile.config_directory.as_bytes().contains(&0)
        {
            Ok(())
        } else {
            Err(EndpointKeyError::UnsupportedProfile)
        }
    }

    pub fn read(
        profile: &Profile,
        home: impl AsRef<Path>,
    ) -> Result<Option<EndpointAPIKey>, EndpointKeyError> {
        Self::validate_profile(profile)?;
        let service = Self::service_name(profile);
        let backend = resolve_secret_backend(home.as_ref())
            .map_err(|_| EndpointKeyError::KeychainUnavailable)?;
        let Some(raw) = backend
            .read(&service)
            .map_err(|_| EndpointKeyError::KeychainUnavailable)?
        else {
            return Ok(None);
        };
        Self::decode(&raw).map(Some)
    }

    pub fn environment_key(
        profile: &Profile,
        home: impl AsRef<Path>,
    ) -> Result<Option<String>, EndpointKeyError> {
        Ok(Self::read(profile, home)?.map(|k| k.value))
    }

    pub fn is_saved(profile: &Profile, home: impl AsRef<Path>) -> Result<bool, EndpointKeyError> {
        Self::validate_profile(profile)?;
        let service = Self::service_name(profile);
        let backend = resolve_secret_backend(home.as_ref())
            .map_err(|_| EndpointKeyError::KeychainUnavailable)?;
        backend
            .exists(&service)
            .map_err(|_| EndpointKeyError::KeychainUnavailable)
    }

    pub fn save(
        key: &EndpointAPIKey,
        profile: &Profile,
        home: impl AsRef<Path>,
    ) -> Result<(), EndpointKeyError> {
        Self::validate_profile(profile)?;
        let service = Self::service_name(profile);
        static SVC_RE: OnceLock<Regex> = OnceLock::new();
        let svc_re = SVC_RE.get_or_init(|| {
            Regex::new(r"^Claudock-endpointkey-[a-f0-9]{64}$").expect("valid regex")
        });
        if !svc_re.is_match(&service) {
            return Err(EndpointKeyError::KeychainWriteFailed);
        }
        let backend = resolve_secret_backend(home.as_ref())
            .map_err(|_| EndpointKeyError::KeychainWriteFailed)?;
        let _guard = keychain_write_lock()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        backend
            .write(&service, key.value.as_bytes())
            .map_err(|_| EndpointKeyError::KeychainWriteFailed)?;
        let readback = backend
            .read(&service)
            .map_err(|_| EndpointKeyError::KeychainWriteFailed)?
            .ok_or(EndpointKeyError::KeychainWriteFailed)?;
        let verified =
            Self::decode(&readback).map_err(|_| EndpointKeyError::KeychainWriteFailed)?;
        if verified != *key {
            return Err(EndpointKeyError::KeychainWriteFailed);
        }
        Ok(())
    }

    pub fn delete(profile: &Profile, home: impl AsRef<Path>) {
        if Self::validate_profile(profile).is_err() {
            return;
        }
        let service = Self::service_name(profile);
        if let Ok(backend) = resolve_secret_backend(home.as_ref()) {
            let _ = backend.delete(&service);
        }
    }

    pub fn decode(data: &[u8]) -> Result<EndpointAPIKey, EndpointKeyError> {
        let stored = data.strip_suffix(b"\n").unwrap_or(data);
        let text = std::str::from_utf8(stored).map_err(|_| EndpointKeyError::InvalidStoredKey)?;
        EndpointAPIKey::stored(text).ok_or(EndpointKeyError::InvalidStoredKey)
    }
}

// ---------------------------------------------------------------------------
// Console Login (`Sources/UsageCore/ConsoleLogin.swift` + Go fallback)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConsoleLoginError {
    UnsupportedProfile,
    KeychainUnavailable,
}

impl ConsoleLoginError {
    pub fn code(&self) -> &'static str {
        match self {
            Self::UnsupportedProfile => "unsupported_profile",
            Self::KeychainUnavailable => "keychain_unavailable",
        }
    }
}

impl fmt::Display for ConsoleLoginError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnsupportedProfile => f.write_str(
                "Only Console profiles added through Claudock can sign in to an Anthropic Console account.",
            ),
            Self::KeychainUnavailable => f.write_str(
                "Claudock could not check the Console sign-in in Keychain. Unlock your Mac and try again.",
            ),
        }
    }
}

impl std::error::Error for ConsoleLoginError {}

pub struct ConsoleLogin;

impl ConsoleLogin {
    pub fn keychain_service(profile: &Profile) -> String {
        ProfileStore::console_login_service(profile)
    }

    pub fn is_signed_in(
        profile: &Profile,
        home: impl AsRef<Path>,
    ) -> Result<bool, ConsoleLoginError> {
        if !profile.auth_kind.is_console()
            || !profile.managed
            || profile.command == "claude"
            || profile.is_vertex
            || profile.discovery_note.is_some()
            || !profile.config_directory.starts_with('/')
            || profile.config_directory.as_bytes().contains(&0)
        {
            return Err(ConsoleLoginError::UnsupportedProfile);
        }
        let service = Self::keychain_service(profile);
        let backend = resolve_secret_backend(home.as_ref())
            .map_err(|_| ConsoleLoginError::KeychainUnavailable)?;
        let found = backend
            .exists(&service)
            .map_err(|_| ConsoleLoginError::KeychainUnavailable)?;
        if found {
            return Ok(true);
        }
        // On file-store backends (Linux / tests), check plaintext fallback in .credentials.json / .claude.json.
        if matches!(backend, SecretBackend::File(_)) {
            return check_plaintext_console_login(&profile.config_directory);
        }
        Ok(false)
    }

    /// Reads `oauthAccount.organizationName` from `.claude.json` (<= 10 MiB), replacing control
    /// and Unicode format characters (including bidi overrides) with spaces, collapsing whitespace,
    /// and truncating to 80 characters with `…`.
    pub fn organization_name(profile: &Profile, home: impl AsRef<Path>) -> Option<String> {
        let path = claude_state_path(profile, home.as_ref());
        let data = read_bounded_regular(&path, MAXIMUM_CLAUDE_STATE_BYTES)?;
        Self::organization_name_from_bytes(&data)
    }

    pub fn organization_name_from_bytes(claude_state: &[u8]) -> Option<String> {
        let root: Value = serde_json::from_slice(claude_state).ok()?;
        let raw = root
            .get("oauthAccount")?
            .get("organizationName")?
            .as_str()?;
        let cleaned: String = raw
            .chars()
            .map(|ch| if is_control_or_format(ch) { ' ' } else { ch })
            .collect();
        let collapsed = cleaned.split_whitespace().collect::<Vec<_>>().join(" ");
        if collapsed.is_empty() {
            return None;
        }
        let count = collapsed.chars().count();
        if count > ORGANIZATION_LIMIT {
            let mut prefix: String = collapsed.chars().take(ORGANIZATION_LIMIT - 1).collect();
            prefix.push('…');
            Some(prefix)
        } else {
            Some(collapsed)
        }
    }
}

fn check_plaintext_console_login(config_dir: &str) -> Result<bool, ConsoleLoginError> {
    let dir = Path::new(config_dir);
    let meta = match fs::metadata(dir) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(_) => return Err(ConsoleLoginError::KeychainUnavailable),
    };
    if !meta.is_dir()
        || meta.uid() != unsafe { libc::geteuid() }
        || (meta.permissions().mode() & 0o022) != 0
    {
        return Err(ConsoleLoginError::KeychainUnavailable);
    }
    for name in [".credentials.json", ".claude.json"] {
        let path = dir.join(name);
        let file = match OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC)
            .open(&path)
        {
            Ok(f) => f,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(_) => return Err(ConsoleLoginError::KeychainUnavailable),
        };
        let fmeta = file
            .metadata()
            .map_err(|_| ConsoleLoginError::KeychainUnavailable)?;
        let is_private = (fmeta.permissions().mode() & 0o077) == 0;
        if !fmeta.is_file()
            || fmeta.nlink() != 1
            || fmeta.uid() != unsafe { libc::geteuid() }
            || fmeta.len() > CREDENTIAL_SIZE_LIMIT as u64
            || (name == ".credentials.json" && !is_private)
        {
            return Err(ConsoleLoginError::KeychainUnavailable);
        }
        let mut data = Vec::new();
        file.take(CREDENTIAL_SIZE_LIMIT as u64 + 1)
            .read_to_end(&mut data)
            .map_err(|_| ConsoleLoginError::KeychainUnavailable)?;
        if data.len() > CREDENTIAL_SIZE_LIMIT {
            return Err(ConsoleLoginError::KeychainUnavailable);
        }
        let root: Value =
            serde_json::from_slice(&data).map_err(|_| ConsoleLoginError::KeychainUnavailable)?;
        let Some(obj) = root.as_object() else {
            return Err(ConsoleLoginError::KeychainUnavailable);
        };
        for key in ["apiKey", "primaryApiKey"] {
            if let Some(val) = obj.get(key) {
                if !is_private {
                    return Err(ConsoleLoginError::KeychainUnavailable);
                }
                let text = val.as_str().ok_or(ConsoleLoginError::KeychainUnavailable)?;
                if !text.is_empty() {
                    ConsoleAPIKey::parse(text)
                        .map_err(|_| ConsoleLoginError::KeychainUnavailable)?;
                    return Ok(true);
                }
            }
        }
    }
    Ok(false)
}

// ---------------------------------------------------------------------------
// Profile Keychain Items (`Sources/UsageCore/ProfileKeychainItems.swift`)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ProfileKeychainItemKind {
    Login,
    ConsoleKey,
    ApiKey,
    EndpointKey,
    LegacyToken,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProfileKeychainItem {
    pub kind: ProfileKeychainItemKind,
    pub service: String,
}

impl ProfileKeychainItem {
    pub fn title(&self) -> &'static str {
        match self.kind {
            ProfileKeychainItemKind::Login => {
                "Claude Code login, shared with anything else that uses this config folder"
            }
            ProfileKeychainItemKind::ConsoleKey => "Console API key from Claude Code's sign-in",
            ProfileKeychainItemKind::ApiKey => "Claudock Console API key",
            ProfileKeychainItemKind::EndpointKey => "Claudock third-party endpoint key",
            ProfileKeychainItemKind::LegacyToken => "Legacy Claudock OAuth token",
        }
    }

    pub fn delete_command(&self) -> String {
        ProfileKeychainItems::delete_command(&self.service)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProfileKeychainLookup {
    pub existing: Vec<ProfileKeychainItem>,
    pub unchecked: Vec<ProfileKeychainItem>,
}

pub struct ProfileKeychainItems;

impl ProfileKeychainItems {
    pub fn items(profile: &Profile) -> Vec<ProfileKeychainItem> {
        if profile.is_vertex
            || profile.discovery_note.is_some()
            || profile.auth_kind == ProfileAuthKind::Codex
            || profile.config_directory.as_bytes().contains(&0)
            || (profile.command != "claude" && !profile.config_directory.starts_with('/'))
        {
            return Vec::new();
        }
        vec![
            ProfileKeychainItem {
                kind: ProfileKeychainItemKind::Login,
                service: ProfileStore::service_name(profile),
            },
            ProfileKeychainItem {
                kind: ProfileKeychainItemKind::ConsoleKey,
                service: ConsoleLogin::keychain_service(profile),
            },
            ProfileKeychainItem {
                kind: ProfileKeychainItemKind::ApiKey,
                service: APIKeyStore::service_name(profile),
            },
            ProfileKeychainItem {
                kind: ProfileKeychainItemKind::EndpointKey,
                service: EndpointKeyStore::service_name(profile),
            },
        ]
    }

    /// Attribute-only existence checks: never reads any secret.
    /// Also detects an already-existing legacy `Claudock-inference-<64hex>` item if present so
    /// removing an older profile still prints its cleanup command, while omitting it when absent.
    pub fn lookup(profile: &Profile, home: impl AsRef<Path>) -> ProfileKeychainLookup {
        let backend = resolve_secret_backend(home.as_ref()).ok();
        Self::lookup_with_backend(profile, backend.as_ref())
    }

    fn lookup_with_backend(
        profile: &Profile,
        backend: Option<&SecretBackend>,
    ) -> ProfileKeychainLookup {
        let all = Self::items(profile);
        if all.is_empty() {
            return ProfileKeychainLookup {
                existing: Vec::new(),
                unchecked: Vec::new(),
            };
        }
        let mut existing = Vec::new();
        let mut unchecked = Vec::new();
        for item in all {
            match backend.map(|b| b.exists(&item.service)) {
                Some(Ok(true)) => existing.push(item),
                Some(Ok(false)) => {}
                _ => unchecked.push(item),
            }
        }
        let legacy_service = ProfileStore::namespaced_service("Claudock-inference-", profile);
        if matches!(backend.map(|b| b.exists(&legacy_service)), Some(Ok(true))) {
            existing.push(ProfileKeychainItem {
                kind: ProfileKeychainItemKind::LegacyToken,
                service: legacy_service,
            });
        }
        ProfileKeychainLookup {
            existing,
            unchecked,
        }
    }

    pub fn delete_command(service: &str) -> String {
        format!(
            "security delete-generic-password -s {}",
            shell_quote(service)
        )
    }
}

// ---------------------------------------------------------------------------
// Secret Backend (macOS `/usr/bin/security` + `CLAUDOCK_CREDENTIAL_STORE=file:`)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BackendError {
    Unavailable,
    WriteFailed,
    TooLarge,
}

enum SecretBackend {
    #[cfg(target_os = "macos")]
    Keychain {
        account: String,
        keychain_path: Option<PathBuf>,
    },
    File(PathBuf),
}

#[cfg(target_os = "macos")]
pub(crate) fn uses_file_credential_store() -> bool {
    env::var("CLAUDOCK_CREDENTIAL_STORE")
        .map(|v| v.starts_with("file:"))
        .unwrap_or(false)
}

fn resolve_secret_backend(home: &Path) -> Result<SecretBackend, BackendError> {
    if let Ok(value) = env::var("CLAUDOCK_CREDENTIAL_STORE")
        && !value.is_empty()
    {
        let path = value
            .strip_prefix("file:")
            .ok_or(BackendError::Unavailable)?;
        if !valid_path(path) {
            return Err(BackendError::Unavailable);
        }
        return Ok(SecretBackend::File(PathBuf::from(path)));
    }

    #[cfg(target_os = "macos")]
    {
        let _ = home;
        let account = current_username().ok_or(BackendError::Unavailable)?;
        let keychain_path = env::var_os("CLAUDOCK_KEYCHAIN_PATH")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from);
        Ok(SecretBackend::Keychain {
            account,
            keychain_path,
        })
    }

    #[cfg(not(target_os = "macos"))]
    {
        Ok(SecretBackend::File(
            ProfileStore::directory(home).join("credentials.json"),
        ))
    }
}

impl SecretBackend {
    fn read(&self, service: &str) -> Result<Option<Vec<u8>>, BackendError> {
        match self {
            #[cfg(target_os = "macos")]
            Self::Keychain {
                account,
                keychain_path,
            } => {
                let (data, status) = run_security_read_secret(
                    service,
                    account,
                    keychain_path.as_deref(),
                    Duration::from_secs(15),
                )?;
                if status == 44 {
                    Ok(None)
                } else if status == 0 {
                    Ok(Some(data))
                } else {
                    Err(BackendError::Unavailable)
                }
            }
            Self::File(path) => file_store_read(path, service),
        }
    }

    fn exists(&self, service: &str) -> Result<bool, BackendError> {
        match self {
            #[cfg(target_os = "macos")]
            Self::Keychain {
                account,
                keychain_path,
            } => {
                let mut args = vec![
                    "find-generic-password".to_owned(),
                    "-a".to_owned(),
                    account.clone(),
                    "-s".to_owned(),
                    service.to_owned(),
                ];
                if let Some(kc) = keychain_path {
                    args.push(kc.to_string_lossy().into_owned());
                }
                let status = run_security_status(&args, Duration::from_secs(2))?;
                if status == 44 {
                    Ok(false)
                } else if status == 0 {
                    Ok(true)
                } else {
                    Err(BackendError::Unavailable)
                }
            }
            Self::File(path) => file_store_exists(path, service),
        }
    }

    fn write(&self, service: &str, data: &[u8]) -> Result<(), BackendError> {
        match self {
            #[cfg(target_os = "macos")]
            Self::Keychain {
                account,
                keychain_path,
            } => {
                let cmd =
                    build_bounded_hex_command(data, account, service, keychain_path.as_deref())
                        .ok_or(BackendError::TooLarge)?;
                run_security_stdin_cmd(&cmd, Duration::from_secs(2))
            }
            Self::File(path) => file_store_write(path, service, data),
        }
    }

    fn delete(&self, service: &str) -> Result<bool, BackendError> {
        match self {
            #[cfg(target_os = "macos")]
            Self::Keychain {
                account,
                keychain_path,
            } => {
                let mut args = vec![
                    "delete-generic-password".to_owned(),
                    "-a".to_owned(),
                    account.clone(),
                    "-s".to_owned(),
                    service.to_owned(),
                ];
                if let Some(kc) = keychain_path {
                    args.push(kc.to_string_lossy().into_owned());
                }
                let status = run_security_status(&args, Duration::from_secs(2))?;
                if status == 44 {
                    Ok(false)
                } else if status == 0 {
                    Ok(true)
                } else {
                    Err(BackendError::WriteFailed)
                }
            }
            Self::File(path) => file_store_delete(path, service),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct SecretFileStoreDoc {
    version: u32,
    items: BTreeMap<String, String>,
}

fn ensure_private_secret_dir(dir: &Path) -> Result<(), BackendError> {
    if let Some(parent) = dir.parent() {
        fs::create_dir_all(parent).map_err(|_| BackendError::Unavailable)?;
    }
    match fs::symlink_metadata(dir) {
        Ok(_) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            if let Err(err) = fs::create_dir(dir)
                && err.kind() != std::io::ErrorKind::AlreadyExists
            {
                return Err(BackendError::Unavailable);
            }
            let _ = fs::set_permissions(dir, fs::Permissions::from_mode(0o700));
        }
        Err(_) => return Err(BackendError::Unavailable),
    }
    let meta = fs::symlink_metadata(dir).map_err(|_| BackendError::Unavailable)?;
    if !meta.file_type().is_dir()
        || meta.uid() != unsafe { libc::geteuid() }
        || (meta.permissions().mode() & 0o077) != 0
    {
        return Err(BackendError::Unavailable);
    }
    Ok(())
}

fn with_secret_file_lock<T, F>(path: &Path, exclusive: bool, op: F) -> Result<T, BackendError>
where
    F: FnOnce(&mut SecretFileStoreDoc, &mut bool) -> Result<T, BackendError>,
{
    let dir = path.parent().ok_or(BackendError::Unavailable)?;
    ensure_private_secret_dir(dir)?;
    let lock_path = dir.join(".credentials-lock");
    let lock = OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(&lock_path)
        .map_err(|_| BackendError::Unavailable)?;
    let meta = lock.metadata().map_err(|_| BackendError::Unavailable)?;
    if !meta.is_file() || meta.nlink() != 1 || meta.uid() != unsafe { libc::geteuid() } {
        return Err(BackendError::Unavailable);
    }
    let _ = lock.set_permissions(fs::Permissions::from_mode(0o600));

    let deadline = Instant::now() + SECRET_LOCK_WAIT;
    loop {
        let res = if exclusive {
            FileExt::try_lock_exclusive(&lock)
        } else {
            FileExt::try_lock_shared(&lock)
        };
        match res {
            Ok(()) => break,
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                if Instant::now() >= deadline {
                    return Err(BackendError::Unavailable);
                }
                thread::sleep(Duration::from_millis(10));
            }
            Err(_) => return Err(BackendError::Unavailable),
        }
    }

    let outcome = (|| {
        let mut doc = match OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC)
            .open(path)
        {
            Ok(file) => {
                let fmeta = file.metadata().map_err(|_| BackendError::Unavailable)?;
                if !fmeta.is_file()
                    || fmeta.nlink() != 1
                    || fmeta.uid() != unsafe { libc::geteuid() }
                    || fmeta.len() > 16 * CREDENTIAL_SIZE_LIMIT as u64
                    || (fmeta.permissions().mode() & 0o077) != 0
                {
                    return Err(BackendError::Unavailable);
                }
                let mut raw = Vec::new();
                file.take(16 * CREDENTIAL_SIZE_LIMIT as u64 + 1)
                    .read_to_end(&mut raw)
                    .map_err(|_| BackendError::Unavailable)?;
                if raw.len() > 16 * CREDENTIAL_SIZE_LIMIT {
                    return Err(BackendError::Unavailable);
                }
                let parsed: SecretFileStoreDoc =
                    serde_json::from_slice(&raw).map_err(|_| BackendError::Unavailable)?;
                if parsed.version != 1 || parsed.items.len() > 10_000 {
                    return Err(BackendError::Unavailable);
                }
                parsed
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => SecretFileStoreDoc {
                version: 1,
                items: BTreeMap::new(),
            },
            Err(_) => return Err(BackendError::Unavailable),
        };

        let mut changed = false;
        let result = op(&mut doc, &mut changed)?;
        if exclusive && changed {
            let mut encoded =
                serde_json::to_vec_pretty(&doc).map_err(|_| BackendError::WriteFailed)?;
            encoded.push(b'\n');
            if encoded.len() > 16 * CREDENTIAL_SIZE_LIMIT {
                return Err(BackendError::TooLarge);
            }
            let tmp = dir.join(format!(".claudock-credentials-{}.tmp", Uuid::new_v4()));
            let mut out = OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
                .open(&tmp)
                .map_err(|_| BackendError::WriteFailed)?;
            let write_ok = (|| -> std::io::Result<()> {
                out.write_all(&encoded)?;
                out.set_permissions(fs::Permissions::from_mode(0o600))?;
                out.sync_all()?;
                Ok(())
            })();
            drop(out);
            if write_ok.is_err() {
                let _ = fs::remove_file(&tmp);
                return Err(BackendError::WriteFailed);
            }
            if fs::rename(&tmp, path).is_err() {
                let _ = fs::remove_file(&tmp);
                return Err(BackendError::WriteFailed);
            }
            if let Ok(dir_fd) = OpenOptions::new()
                .read(true)
                .custom_flags(libc::O_DIRECTORY | libc::O_CLOEXEC)
                .open(dir)
            {
                let _ = dir_fd.sync_all();
            }
        }
        Ok(result)
    })();

    let _ = FileExt::unlock(&lock);
    outcome
}

fn file_store_read(path: &Path, service: &str) -> Result<Option<Vec<u8>>, BackendError> {
    with_secret_file_lock(path, false, |doc, _| {
        Ok(doc.items.get(service).map(|s| s.as_bytes().to_vec()))
    })
}

fn file_store_exists(path: &Path, service: &str) -> Result<bool, BackendError> {
    with_secret_file_lock(path, false, |doc, _| Ok(doc.items.contains_key(service)))
}

fn file_store_write(path: &Path, service: &str, data: &[u8]) -> Result<(), BackendError> {
    if data.len() > CREDENTIAL_SIZE_LIMIT {
        return Err(BackendError::TooLarge);
    }
    let text = std::str::from_utf8(data)
        .map_err(|_| BackendError::WriteFailed)?
        .to_owned();
    with_secret_file_lock(path, true, |doc, changed| {
        doc.items.insert(service.to_owned(), text);
        *changed = true;
        Ok(())
    })
}

fn file_store_delete(path: &Path, service: &str) -> Result<bool, BackendError> {
    with_secret_file_lock(path, true, |doc, changed| {
        let existed = doc.items.remove(service).is_some();
        if existed {
            *changed = true;
        }
        Ok(existed)
    })
}

#[cfg(target_os = "macos")]
fn current_username() -> Option<String> {
    let euid = unsafe { libc::geteuid() };
    let pw = unsafe { libc::getpwuid(euid) };
    if !pw.is_null() && !unsafe { (*pw).pw_name }.is_null() {
        let cstr = unsafe { std::ffi::CStr::from_ptr((*pw).pw_name) };
        if let Ok(name) = cstr.to_str()
            && !name.is_empty()
        {
            return Some(name.to_owned());
        }
    }
    env::var("USER")
        .or_else(|_| env::var("USERNAME"))
        .ok()
        .filter(|s| !s.is_empty())
}

#[cfg(target_os = "macos")]
fn escape_security_i_quoted(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for ch in text.chars() {
        if ch == '\\' || ch == '"' {
            out.push('\\');
        }
        out.push(ch);
    }
    out
}

#[cfg(target_os = "macos")]
fn build_bounded_hex_command(
    data: &[u8],
    account: &str,
    service: &str,
    keychain_path: Option<&Path>,
) -> Option<Vec<u8>> {
    if data.len() > 2016 {
        return None;
    }
    let suffix = match keychain_path {
        Some(p) => {
            let text = p.to_str()?;
            format!("\" \"{}\"\n", escape_security_i_quoted(text))
        }
        None => "\"\n".to_owned(),
    };
    let prefix = format!("add-generic-password -U -a \"{account}\" -s \"{service}\" -X \"");
    let total = prefix
        .len()
        .checked_add(data.len().checked_mul(2)?)?
        .checked_add(suffix.len())?;
    if total > 4032 {
        return None;
    }
    let mut cmd = String::with_capacity(total);
    cmd.push_str(&prefix);
    cmd.push_str(&hex_lower(data));
    cmd.push_str(&suffix);
    Some(cmd.into_bytes())
}

#[cfg(target_os = "macos")]
fn run_security_read_secret(
    service: &str,
    account: &str,
    keychain_path: Option<&Path>,
    timeout: Duration,
) -> Result<(Vec<u8>, i32), BackendError> {
    let mut command = Command::new("/usr/bin/security");
    command
        .args(["find-generic-password", "-a", account, "-s", service, "-w"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    if let Some(kc) = keychain_path {
        command.arg(kc);
    }
    let mut child = command.spawn().map_err(|_| BackendError::Unavailable)?;
    let stdout = child.stdout.take().ok_or(BackendError::Unavailable)?;
    let reader = thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = stdout.take(32_768).read_to_end(&mut buf);
        buf
    });
    let deadline = Instant::now() + timeout;
    let status = loop {
        match child.try_wait() {
            Ok(Some(st)) => break st,
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    let _ = reader.join();
                    return Err(BackendError::Unavailable);
                }
                thread::sleep(Duration::from_millis(5));
            }
            Err(_) => {
                let _ = child.kill();
                let _ = child.wait();
                let _ = reader.join();
                return Err(BackendError::Unavailable);
            }
        }
    };
    let output = reader.join().map_err(|_| BackendError::Unavailable)?;
    Ok((output, status.code().unwrap_or(-1)))
}

#[cfg(target_os = "macos")]
fn run_security_status(args: &[String], timeout: Duration) -> Result<i32, BackendError> {
    let mut child = Command::new("/usr/bin/security")
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|_| BackendError::Unavailable)?;
    let deadline = Instant::now() + timeout;
    let status = loop {
        match child.try_wait() {
            Ok(Some(st)) => break st,
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(BackendError::Unavailable);
                }
                thread::sleep(Duration::from_millis(5));
            }
            Err(_) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(BackendError::Unavailable);
            }
        }
    };
    Ok(status.code().unwrap_or(-1))
}

#[cfg(target_os = "macos")]
fn run_security_stdin_cmd(command_bytes: &[u8], timeout: Duration) -> Result<(), BackendError> {
    let mut child = Command::new("/usr/bin/security")
        .arg("-i")
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|_| BackendError::WriteFailed)?;
    let mut stdin = child.stdin.take().ok_or(BackendError::WriteFailed)?;
    let payload = command_bytes.to_vec();
    let writer = thread::spawn(move || -> std::io::Result<()> {
        stdin.write_all(&payload)?;
        stdin.flush()?;
        Ok(())
    });
    let deadline = Instant::now() + timeout;
    let status = loop {
        match child.try_wait() {
            Ok(Some(st)) => break st,
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    let _ = writer.join();
                    return Err(BackendError::WriteFailed);
                }
                thread::sleep(Duration::from_millis(5));
            }
            Err(_) => {
                let _ = child.kill();
                let _ = child.wait();
                let _ = writer.join();
                return Err(BackendError::WriteFailed);
            }
        }
    };
    let ok = writer.join().ok().and_then(Result::ok).is_some();
    if ok && status.success() {
        Ok(())
    } else {
        Err(BackendError::WriteFailed)
    }
}

fn claude_state_path(profile: &Profile, home: &Path) -> PathBuf {
    if profile.command == "claude" {
        home.join(".claude.json")
    } else {
        PathBuf::from(&profile.config_directory).join(".claude.json")
    }
}

pub(crate) fn read_bounded_regular(path: &Path, limit: u64) -> Option<Vec<u8>> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK | libc::O_CLOEXEC)
        .open(path)
        .ok()?;
    let meta = file.metadata().ok()?;
    if !meta.is_file() || meta.len() > limit {
        return None;
    }
    let mut data = Vec::with_capacity((meta.len() as usize).min(65_536));
    file.take(limit + 1).read_to_end(&mut data).ok()?;
    if data.len() as u64 > limit {
        return None;
    }
    Some(data)
}

/// Matches Unicode General Category `Cc` (control) and `Cf` (format, including bidi overrides),
/// matching Foundation's `CharacterSet.controlCharacters`.
pub fn is_control_or_format(ch: char) -> bool {
    if ch.is_control() {
        return true;
    }
    matches!(
        ch,
        '\u{00AD}'
            | '\u{0600}'..='\u{0605}'
            | '\u{061C}'
            | '\u{06DD}'
            | '\u{070F}'
            | '\u{0890}'..='\u{0891}'
            | '\u{08E2}'
            | '\u{180E}'
            | '\u{200B}'..='\u{200F}'
            | '\u{202A}'..='\u{202E}'
            | '\u{2060}'..='\u{2064}'
            | '\u{2066}'..='\u{206F}'
            | '\u{FEFF}'
            | '\u{FFF9}'..='\u{FFFB}'
            | '\u{110BD}'
            | '\u{110CD}'
            | '\u{13430}'..='\u{1343F}'
            | '\u{1BCA0}'..='\u{1BCA3}'
            | '\u{1D173}'..='\u{1D17A}'
            | '\u{E0001}'
            | '\u{E0020}'..='\u{E007F}'
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn console_api_key_parsing_refusals_and_redaction() {
        let k = ConsoleAPIKey::parse("  sk-ant-api03-abc123_XYZ-99 \n").unwrap();
        assert_eq!(k.secret_value(), "sk-ant-api03-abc123_XYZ-99");
        assert_eq!(format!("{k:?}"), "Console API key");
        assert_eq!(format!("{k}"), "Console API key");
        assert!(!format!("{k:?}").contains("sk-ant-"));

        let exp = ConsoleAPIKey::parse("export ANTHROPIC_API_KEY='sk-ant-usr-key_123'").unwrap();
        assert_eq!(exp.secret_value(), "sk-ant-usr-key_123");

        let exp_dq =
            ConsoleAPIKey::parse("export\tANTHROPIC_API_KEY=\"sk-ant-api03-quoted\"").unwrap();
        assert_eq!(exp_dq.secret_value(), "sk-ant-api03-quoted");

        assert_eq!(
            ConsoleAPIKey::parse("sk-ant-oat01-token"),
            Err(APIKeyError::OAuthToken)
        );
        assert_eq!(
            ConsoleAPIKey::parse("sk-ant-ort01-refresh"),
            Err(APIKeyError::OAuthToken)
        );
        assert_eq!(
            ConsoleAPIKey::parse("sk-ant-admin01-secret"),
            Err(APIKeyError::AdminKey)
        );
        assert_eq!(
            ConsoleAPIKey::parse("sk-ant-sid01-session"),
            Err(APIKeyError::NotAnAPIKey)
        );
        assert_eq!(
            ConsoleAPIKey::parse("sk-ant-si01-session"),
            Err(APIKeyError::NotAnAPIKey)
        );
        assert_eq!(
            ConsoleAPIKey::parse("sk-ant-cc01-session"),
            Err(APIKeyError::NotAnAPIKey)
        );
        assert_eq!(
            ConsoleAPIKey::parse("sk-ant-ccsr01-session"),
            Err(APIKeyError::NotAnAPIKey)
        );
        assert_eq!(
            ConsoleAPIKey::parse("not-a-key"),
            Err(APIKeyError::InvalidKey)
        );
        assert_eq!(
            ConsoleAPIKey::parse(&format!("sk-ant-api03-{}", "a".repeat(520))),
            Err(APIKeyError::InvalidKey)
        );
    }

    #[test]
    fn endpoint_api_key_parsing_and_redaction() {
        let raw = EndpointAPIKey::parse("  ds-live-secret_12345  \n").unwrap();
        assert_eq!(raw.secret_value(), "ds-live-secret_12345");
        assert_eq!(format!("{raw:?}"), "Endpoint API key");
        assert!(!format!("{raw:?}").contains("ds-live"));

        // Base64 padded raw key with trailing `==` must NOT be misparsed as assignment.
        let b64 = EndpointAPIKey::parse("YWJjZGVm==").unwrap();
        assert_eq!(b64.secret_value(), "YWJjZGVm==");

        let exp = EndpointAPIKey::parse("export DEEPSEEK_API_KEY=\"ds-key-1\"").unwrap();
        assert_eq!(exp.secret_value(), "ds-key-1");

        let assign = EndpointAPIKey::parse("API_KEY='ds-key-2'").unwrap();
        assert_eq!(assign.secret_value(), "ds-key-2");

        // Refuses Anthropic keys case-insensitively.
        assert_eq!(
            EndpointAPIKey::parse("sk-ant-api03-secret"),
            Err(EndpointKeyError::AnthropicKey)
        );
        assert_eq!(
            EndpointAPIKey::parse("SK-ANT-api03-secret"),
            Err(EndpointKeyError::AnthropicKey)
        );
        assert_eq!(
            EndpointAPIKey::parse("'unmatched"),
            Err(EndpointKeyError::InvalidKey)
        );
        assert_eq!(
            EndpointAPIKey::parse("key with space"),
            Err(EndpointKeyError::InvalidKey)
        );
    }

    #[test]
    fn console_login_organization_sanitizes_control_bidi_and_truncates() {
        let payload = serde_json::json!({
            "oauthAccount": {
                "organizationName": "  Acme\u{202E}\tCorp\n\u{200B}Ltd  "
            }
        });
        assert_eq!(
            ConsoleLogin::organization_name_from_bytes(&serde_json::to_vec(&payload).unwrap())
                .as_deref(),
            Some("Acme Corp Ltd")
        );

        let long_name = "A".repeat(100);
        let payload_long = serde_json::json!({
            "oauthAccount": { "organizationName": long_name }
        });
        let truncated =
            ConsoleLogin::organization_name_from_bytes(&serde_json::to_vec(&payload_long).unwrap())
                .unwrap();
        assert_eq!(truncated.chars().count(), 80);
        assert!(truncated.ends_with('…'));
    }

    #[test]
    fn keychain_items_list_lookup_and_shell_quote_delete_command() {
        let p = Profile::new("claude-work", "/Users/test/work");
        let items = ProfileKeychainItems::items(&p);
        assert_eq!(items.len(), 4);
        assert_eq!(items[0].kind, ProfileKeychainItemKind::Login);
        assert_eq!(items[1].kind, ProfileKeychainItemKind::ConsoleKey);
        assert_eq!(items[2].kind, ProfileKeychainItemKind::ApiKey);
        assert_eq!(items[3].kind, ProfileKeychainItemKind::EndpointKey);
        assert_eq!(
            ProfileKeychainItems::delete_command("Claude Code-credentials"),
            "security delete-generic-password -s 'Claude Code-credentials'"
        );
        assert_eq!(
            ProfileKeychainItems::delete_command("weird'svc"),
            "security delete-generic-password -s 'weird'\\''svc'"
        );

        // Lookup omits missing legacy item and surfaces an existing legacy item only in `existing`.
        let dir = tempfile::tempdir().unwrap();
        fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o700)).unwrap();
        let store_path = dir.path().join("credentials.json");
        let backend = SecretBackend::File(store_path.clone());

        let clean = ProfileKeychainItems::lookup_with_backend(&p, Some(&backend));
        assert!(clean.existing.is_empty());
        assert!(clean.unchecked.is_empty());

        let legacy_svc = ProfileStore::namespaced_service("Claudock-inference-", &p);
        backend.write(&legacy_svc, b"{}").unwrap();
        let with_legacy = ProfileKeychainItems::lookup_with_backend(&p, Some(&backend));
        assert_eq!(with_legacy.existing.len(), 1);
        assert_eq!(
            with_legacy.existing[0].kind,
            ProfileKeychainItemKind::LegacyToken
        );
        assert_eq!(with_legacy.existing[0].service, legacy_svc);
        assert!(with_legacy.unchecked.is_empty());

        // Unavailable backend reports only the 4 active items as unchecked, never the legacy item.
        let unavail = ProfileKeychainItems::lookup_with_backend(&p, None);
        assert!(unavail.existing.is_empty());
        assert_eq!(unavail.unchecked.len(), 4);
    }
}
