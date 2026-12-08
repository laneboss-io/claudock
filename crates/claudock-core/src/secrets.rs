use crate::credentials::CREDENTIAL_SIZE_LIMIT;
use crate::oauth::valid_token;
#[cfg(any(target_os = "macos", test))]
use crate::profile::hex_lower;
use crate::profile::{Profile, ProfileAuthKind, ProfileStore, valid_path};
use crate::shell_quote;
use chrono::{DateTime, Utc};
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
// Inference / Mint Tokens (`Sources/UsageCore/MintToken.swift`)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MintTokenError {
    UnsupportedProfile,
    LoginRequired,
    InvalidCode,
    StateMismatch,
    InvalidResponse,
    AccountMismatch,
    AccountChanged,
    IdentityUnavailable,
    Network,
    ExchangeFailed,
    KeychainUnavailable,
    KeychainWriteFailed,
    KeychainDeleteFailed,
    TokenTooLarge,
    InvalidToken,
    InvalidExpiry,
    TokenExpired,
}

impl MintTokenError {
    pub fn code(&self) -> &'static str {
        match self {
            Self::UnsupportedProfile => "unsupported_profile",
            Self::LoginRequired => "login_required",
            Self::InvalidCode => "invalid_code",
            Self::StateMismatch => "state_mismatch",
            Self::InvalidResponse => "invalid_response",
            Self::AccountMismatch => "account_mismatch",
            Self::AccountChanged => "account_changed",
            Self::IdentityUnavailable => "identity_unavailable",
            Self::Network => "network",
            Self::ExchangeFailed => "exchange_failed",
            Self::KeychainUnavailable => "keychain_unavailable",
            Self::KeychainWriteFailed => "keychain_write_failed",
            Self::KeychainDeleteFailed => "keychain_delete_failed",
            Self::TokenTooLarge => "token_too_large",
            Self::InvalidToken => "invalid_token",
            Self::InvalidExpiry => "invalid_expiry",
            Self::TokenExpired => "token_expired",
        }
    }
}

impl fmt::Display for MintTokenError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnsupportedProfile => f.write_str("Choose a supported Claude subscription profile."),
            Self::LoginRequired => f.write_str(
                "Sign in to this profile with Claude Code first, then create its inference token.",
            ),
            Self::InvalidCode => {
                f.write_str("Paste the complete authorization code, including its #state suffix.")
            }
            Self::StateMismatch => f.write_str(
                "This code belongs to a different sign-in attempt. Open the browser again and use the new code.",
            ),
            Self::InvalidResponse => f.write_str(
                "The inference token or its saved information is invalid. Replace the token or restart browser authorization.",
            ),
            Self::AccountMismatch => f.write_str(
                "The account information does not match this profile. Use the matching account or replace its token.",
            ),
            Self::AccountChanged => f.write_str(
                "This profile's login changed while saving its token. Try again with the current account.",
            ),
            Self::IdentityUnavailable => f.write_str(
                "Claude did not return a verifiable account identity. Keep using the normal Claude Code login.",
            ),
            Self::Network => f.write_str(
                "Could not complete authorization with Claude. Open the browser again to retry.",
            ),
            Self::ExchangeFailed => f.write_str(
                "Claude rejected this authorization. Open the browser again and use a fresh code.",
            ),
            Self::KeychainUnavailable => f.write_str(
                "The inference token's Keychain item is unavailable. Unlock your Mac and try again.",
            ),
            Self::KeychainWriteFailed => f.write_str(
                "The inference token could not be saved and verified in Keychain. Your existing Claude login was preserved.",
            ),
            Self::KeychainDeleteFailed => f.write_str(
                "The inference token could not be deleted from Keychain. Unlock your Mac and try again.",
            ),
            Self::TokenTooLarge => f.write_str(
                "This token exceeds the supported secure storage size. Your existing Claude login was preserved.",
            ),
            Self::InvalidToken => f.write_str(
                "Paste the raw sk-ant-oat01- token, or one complete export CLAUDE_CODE_OAUTH_TOKEN assignment. Do not include other commands.",
            ),
            Self::InvalidExpiry => f.write_str(
                "The token expiration date is invalid. Leave it unknown unless you know the actual expiration.",
            ),
            Self::TokenExpired => f.write_str(
                "The imported inference token has expired. Replace it in Manage token.",
            ),
        }
    }
}

impl std::error::Error for MintTokenError {}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MintAccountIdentity {
    #[serde(rename = "accountUUID")]
    pub account_uuid: String,
    #[serde(rename = "organizationUUID")]
    pub organization_uuid: String,
}

impl MintAccountIdentity {
    pub fn new(account_uuid: &str, organization_uuid: &str) -> Result<Self, MintTokenError> {
        let account =
            Uuid::parse_str(account_uuid).map_err(|_| MintTokenError::IdentityUnavailable)?;
        let org =
            Uuid::parse_str(organization_uuid).map_err(|_| MintTokenError::IdentityUnavailable)?;
        Ok(Self {
            account_uuid: account.to_string().to_lowercase(),
            organization_uuid: org.to_string().to_lowercase(),
        })
    }

    pub fn cached(profile: &Profile, home: impl AsRef<Path>) -> Result<Self, MintTokenError> {
        let path = claude_state_path(profile, home.as_ref());
        let file = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC)
            .open(&path)
            .map_err(|_| MintTokenError::LoginRequired)?;
        let meta = file.metadata().map_err(|_| MintTokenError::LoginRequired)?;
        if !meta.is_file() || meta.len() > MAXIMUM_CLAUDE_STATE_BYTES {
            return Err(MintTokenError::LoginRequired);
        }
        let mut data = Vec::with_capacity((meta.len() as usize).min(65_536));
        file.take(MAXIMUM_CLAUDE_STATE_BYTES + 1)
            .read_to_end(&mut data)
            .map_err(|_| MintTokenError::LoginRequired)?;
        if data.len() as u64 > MAXIMUM_CLAUDE_STATE_BYTES {
            return Err(MintTokenError::LoginRequired);
        }
        let root: Value =
            serde_json::from_slice(&data).map_err(|_| MintTokenError::LoginRequired)?;
        let account = root
            .get("oauthAccount")
            .and_then(Value::as_object)
            .ok_or(MintTokenError::LoginRequired)?;
        let acct_id = account
            .get("accountUuid")
            .and_then(Value::as_str)
            .ok_or(MintTokenError::LoginRequired)?;
        let org_id = account
            .get("organizationUuid")
            .and_then(Value::as_str)
            .ok_or(MintTokenError::LoginRequired)?;
        Self::new(acct_id, org_id).map_err(|_| MintTokenError::LoginRequired)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum MintTokenProvenance {
    Browser,
    Pasted,
}

#[derive(Clone, PartialEq, Eq)]
pub struct MintToken {
    access_token: String,
    pub expires_at: Option<DateTime<Utc>>,
    pub provenance: MintTokenProvenance,
    pub identity: Option<MintAccountIdentity>,
}

impl fmt::Debug for MintToken {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("MintToken")
            .field("access_token", &"<redacted>")
            .field("expires_at", &self.expires_at)
            .field("provenance", &self.provenance)
            .field("identity", &self.identity)
            .finish()
    }
}

impl MintToken {
    pub fn new(
        access_token: String,
        expires_at: Option<DateTime<Utc>>,
        identity: Option<MintAccountIdentity>,
        provenance: MintTokenProvenance,
    ) -> Self {
        Self {
            access_token,
            expires_at,
            provenance,
            identity,
        }
    }

    pub fn access_token(&self) -> &str {
        &self.access_token
    }

    pub fn identity_verified(&self) -> bool {
        self.provenance == MintTokenProvenance::Browser && self.identity.is_some()
    }

    pub fn parse_imported(
        raw: &str,
        expires_at: Option<DateTime<Utc>>,
        identity: Option<MintAccountIdentity>,
    ) -> Result<Self, MintTokenError> {
        if raw.len() > 32_768 {
            return Err(MintTokenError::TokenTooLarge);
        }
        let mut token = raw.trim();
        static EXPORT_RE: OnceLock<Regex> = OnceLock::new();
        let export_re = EXPORT_RE.get_or_init(|| {
            Regex::new(r"^export[ \t]+CLAUDE_CODE_OAUTH_TOKEN=").expect("valid regex")
        });
        if let Some(m) = export_re.find(token) {
            token = &token[m.end()..];
            if let Some(quote) = token.as_bytes().first().copied()
                && (quote == b'\'' || quote == b'"')
            {
                if token.len() < 2 || token.as_bytes().last().copied() != Some(quote) {
                    return Err(MintTokenError::InvalidToken);
                }
                token = &token[1..token.len() - 1];
            }
        }
        if !Self::valid_imported_token(token) {
            return Err(MintTokenError::InvalidToken);
        }
        if let Some(expiry) = expires_at
            && (expiry.timestamp() < 0
                || (expiry.timestamp() == 0 && expiry.timestamp_subsec_nanos() == 0))
        {
            return Err(MintTokenError::InvalidExpiry);
        }
        Ok(Self {
            access_token: token.to_owned(),
            expires_at,
            provenance: MintTokenProvenance::Pasted,
            identity,
        })
    }

    pub fn valid_imported_token(token: &str) -> bool {
        let prefix = "sk-ant-oat01-";
        token.starts_with(prefix)
            && token.len() > prefix.len()
            && token.len() <= 16_384
            && token.bytes().all(|b| {
                b.is_ascii_alphanumeric()
                    || matches!(b, b'.' | b'_' | b'~' | b'+' | b'/' | b'=' | b'-')
            })
    }

    pub fn parse_response(
        data: &[u8],
        now: DateTime<Utc>,
        expected: &MintAccountIdentity,
    ) -> Result<Self, MintTokenError> {
        if data.len() > 131_072 {
            return Err(MintTokenError::InvalidResponse);
        }
        let root: Value =
            serde_json::from_slice(data).map_err(|_| MintTokenError::InvalidResponse)?;
        let obj = root.as_object().ok_or(MintTokenError::InvalidResponse)?;
        let access = obj
            .get("access_token")
            .and_then(Value::as_str)
            .filter(|s| valid_token(s))
            .ok_or(MintTokenError::InvalidResponse)?;
        let expiry_secs = match obj.get("expires_in") {
            Some(Value::Number(n)) => n
                .as_f64()
                .filter(|v| v.is_finite() && *v > 0.0 && *v <= 315_360_000.0)
                .ok_or(MintTokenError::InvalidResponse)?,
            _ => return Err(MintTokenError::InvalidResponse),
        };
        let scope = obj
            .get("scope")
            .and_then(Value::as_str)
            .ok_or(MintTokenError::InvalidResponse)?;
        let scopes: std::collections::HashSet<&str> = scope.split_whitespace().collect();
        if scopes.len() != 1 || !scopes.contains("user:inference") {
            return Err(MintTokenError::InvalidResponse);
        }
        if let Some(kind) = obj.get("token_type")
            && !kind
                .as_str()
                .is_some_and(|s| s.eq_ignore_ascii_case("bearer"))
        {
            return Err(MintTokenError::InvalidResponse);
        }
        let account_id = obj
            .get("account")
            .and_then(Value::as_object)
            .and_then(|a| a.get("uuid"))
            .and_then(Value::as_str)
            .ok_or(MintTokenError::IdentityUnavailable)?;
        let org_id = obj
            .get("organization")
            .and_then(Value::as_object)
            .and_then(|o| o.get("uuid"))
            .and_then(Value::as_str)
            .ok_or(MintTokenError::IdentityUnavailable)?;
        let identity = MintAccountIdentity::new(account_id, org_id)?;
        if identity != *expected {
            return Err(MintTokenError::AccountMismatch);
        }
        let whole_secs = expiry_secs.trunc() as i64;
        let sub_nanos = ((expiry_secs - whole_secs as f64) * 1e9).round() as i64;
        let expires_at =
            now + chrono::Duration::seconds(whole_secs) + chrono::Duration::nanoseconds(sub_nanos);
        Ok(Self::new(
            access.to_owned(),
            Some(expires_at),
            Some(identity),
            MintTokenProvenance::Browser,
        ))
    }
}

/// Separate browser PKCE authorization flow for a 1-year `user:inference` token.
/// Never rotates or overwrites usage OAuth credentials.
#[derive(Clone)]
pub struct MintTokenFlow {
    profile: Profile,
    expected_identity: MintAccountIdentity,
    verifier: String,
    state: String,
}

impl fmt::Debug for MintTokenFlow {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("MintTokenFlow")
            .field("profile", &self.profile.command)
            .field("expected_identity", &self.expected_identity)
            .field("verifier", &"<redacted>")
            .field("state", &"<redacted>")
            .finish()
    }
}

impl MintTokenFlow {
    pub const CLIENT_ID: &'static str = "9d1c250a-e61b-44d9-88ed-5944d1962f5e";
    pub const REDIRECT_URI: &'static str = "https://platform.claude.com/oauth/code/callback";
    pub const AUTHORIZE_URL: &'static str = "https://claude.com/cai/oauth/authorize";
    pub const TOKEN_LIFETIME_SECS: u64 = 31_536_000;

    pub fn start(profile: Profile, home: impl AsRef<Path>) -> Result<Self, MintTokenError> {
        MintTokenStore::validate_profile(&profile)?;
        let expected_identity = MintAccountIdentity::cached(&profile, home)?;
        let verifier = random_base64url(32)?;
        let state = random_base64url(32)?;
        Ok(Self {
            profile,
            expected_identity,
            verifier,
            state,
        })
    }

    pub fn from_parts(
        profile: Profile,
        expected_identity: MintAccountIdentity,
        verifier: String,
        state: String,
    ) -> Self {
        Self {
            profile,
            expected_identity,
            verifier,
            state,
        }
    }

    pub fn profile(&self) -> &Profile {
        &self.profile
    }

    pub fn state(&self) -> &str {
        &self.state
    }

    pub fn verifier(&self) -> &str {
        &self.verifier
    }

    pub fn authorization_url(&self) -> String {
        use sha2::{Digest, Sha256};
        let digest = Sha256::digest(self.verifier.as_bytes());
        let challenge = base64url_encode(&digest);
        let url = reqwest::Url::parse_with_params(
            Self::AUTHORIZE_URL,
            &[
                ("code", "true"),
                ("client_id", Self::CLIENT_ID),
                ("response_type", "code"),
                ("redirect_uri", Self::REDIRECT_URI),
                ("scope", "user:inference"),
                ("code_challenge", challenge.as_str()),
                ("code_challenge_method", "S256"),
                ("state", self.state.as_str()),
            ],
        )
        .expect("static authorization URL is valid");
        url.into()
    }

    pub fn token_endpoint() -> Result<String, MintTokenError> {
        #[cfg(feature = "test-endpoints")]
        {
            let value = env::var("CLAUDOCK_TEST_MINT_TOKEN_ENDPOINT")
                .unwrap_or_else(|_| "http://127.0.0.1:9/v1/oauth/token".to_owned());
            let url = reqwest::Url::parse(&value).map_err(|_| MintTokenError::Network)?;
            if url.scheme() != "http" || url.host_str() != Some("127.0.0.1") {
                return Err(MintTokenError::Network);
            }
            Ok(value)
        }
        #[cfg(not(feature = "test-endpoints"))]
        {
            Ok("https://platform.claude.com/v1/oauth/token".to_owned())
        }
    }

    pub fn build_exchange_payload(&self, pasted_code: &str) -> Result<Value, MintTokenError> {
        let trimmed = pasted_code.trim();
        let parts: Vec<&str> = trimmed.split('#').collect();
        if parts.len() != 2
            || parts[0].is_empty()
            || parts[0].len() > 4096
            || !parts[0].bytes().all(|b| (0x21..=0x7E).contains(&b))
        {
            return Err(MintTokenError::InvalidCode);
        }
        if parts[1] != self.state {
            return Err(MintTokenError::StateMismatch);
        }
        Ok(serde_json::json!({
            "grant_type": "authorization_code",
            "code": parts[0],
            "redirect_uri": Self::REDIRECT_URI,
            "client_id": Self::CLIENT_ID,
            "code_verifier": self.verifier,
            "state": self.state,
            "expires_in": Self::TOKEN_LIFETIME_SECS,
        }))
    }

    pub fn finish(
        &self,
        pasted_code: &str,
        home: impl AsRef<Path>,
    ) -> Result<MintToken, MintTokenError> {
        let home = home.as_ref();
        self.finish_with(
            pasted_code,
            |p| MintAccountIdentity::cached(p, home),
            Self::exchange,
            |token, p| MintTokenStore::save(token, p, home),
            Utc::now(),
        )
    }

    pub fn finish_with<I, T, S>(
        &self,
        pasted_code: &str,
        mut current_identity: I,
        transport: T,
        save: S,
        now: DateTime<Utc>,
    ) -> Result<MintToken, MintTokenError>
    where
        I: FnMut(&Profile) -> Result<MintAccountIdentity, MintTokenError>,
        T: FnOnce(&Value) -> Result<(Vec<u8>, u16), MintTokenError>,
        S: FnOnce(&MintToken, &Profile) -> Result<(), MintTokenError>,
    {
        MintTokenStore::validate_profile(&self.profile)?;
        if current_identity(&self.profile)? != self.expected_identity {
            return Err(MintTokenError::AccountChanged);
        }
        let payload = self.build_exchange_payload(pasted_code)?;
        let (data, status) = transport(&payload)?;
        if status != 200 {
            return Err(MintTokenError::ExchangeFailed);
        }
        let token = MintToken::parse_response(&data, now, &self.expected_identity)?;
        if current_identity(&self.profile)? != self.expected_identity {
            return Err(MintTokenError::AccountChanged);
        }
        save(&token, &self.profile)?;
        Ok(token)
    }

    fn exchange(payload: &Value) -> Result<(Vec<u8>, u16), MintTokenError> {
        let endpoint = Self::token_endpoint()?;
        let builder = reqwest::blocking::Client::builder()
            .timeout(Duration::from_secs(30))
            .redirect(reqwest::redirect::Policy::none());
        #[cfg(feature = "test-endpoints")]
        let builder = builder.no_proxy();
        let client = builder.build().map_err(|_| MintTokenError::Network)?;

        let response = client
            .post(endpoint)
            .header("Content-Type", "application/json")
            .header("Accept", "application/json")
            .json(payload)
            .send()
            .map_err(|_| MintTokenError::Network)?;
        let status = response.status().as_u16();
        let mut data = Vec::new();
        response
            .take(131_073)
            .read_to_end(&mut data)
            .map_err(|_| MintTokenError::Network)?;
        if data.len() > 131_072 {
            return Err(MintTokenError::InvalidResponse);
        }
        Ok((data, status))
    }
}

fn random_base64url(len: usize) -> Result<String, MintTokenError> {
    let mut bytes = vec![0u8; len];
    let mut urandom =
        fs::File::open("/dev/urandom").map_err(|_| MintTokenError::InvalidResponse)?;
    urandom
        .read_exact(&mut bytes)
        .map_err(|_| MintTokenError::InvalidResponse)?;
    Ok(base64url_encode(&bytes))
}

fn base64url_encode(input: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b0 = chunk[0];
        let b1 = if chunk.len() > 1 { chunk[1] } else { 0 };
        let b2 = if chunk.len() > 2 { chunk[2] } else { 0 };
        let triple = ((b0 as u32) << 16) | ((b1 as u32) << 8) | (b2 as u32);
        out.push(TABLE[((triple >> 18) & 0x3F) as usize] as char);
        out.push(TABLE[((triple >> 12) & 0x3F) as usize] as char);
        if chunk.len() > 1 {
            out.push(TABLE[((triple >> 6) & 0x3F) as usize] as char);
        }
        if chunk.len() > 2 {
            out.push(TABLE[(triple & 0x3F) as usize] as char);
        }
    }
    out
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MintTokenStatus {
    NotConfigured,
    Active { expires_at: DateTime<Utc> },
    Expired { expires_at: DateTime<Utc> },
    Imported { expires_at: Option<DateTime<Utc>> },
}

impl MintTokenStatus {
    /// Returns `true` when the saved inference token is usable for launching Claude Code
    /// (`Active` browser-minted token or non-expired `Imported` pasted token).
    pub fn is_usable(&self) -> bool {
        matches!(self, Self::Active { .. } | Self::Imported { .. })
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct StoredMintToken {
    version: u32,
    #[serde(rename = "accessToken")]
    access_token: String,
    #[serde(default, rename = "expiresAt", skip_serializing_if = "Option::is_none")]
    expires_at: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    identity: Option<MintAccountIdentity>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    provenance: Option<MintTokenProvenance>,
}

pub struct MintTokenStore;

impl MintTokenStore {
    pub fn service_name(profile: &Profile) -> String {
        ProfileStore::namespaced_service("Claudock-inference-", profile)
    }

    pub fn validate_profile(profile: &Profile) -> Result<(), MintTokenError> {
        if profile.auth_kind == ProfileAuthKind::Subscription
            && !profile.is_vertex
            && profile.discovery_note.is_none()
            && profile.config_directory.starts_with('/')
            && !profile.config_directory.as_bytes().contains(&0)
        {
            Ok(())
        } else {
            Err(MintTokenError::UnsupportedProfile)
        }
    }

    pub fn read(
        profile: &Profile,
        home: impl AsRef<Path>,
    ) -> Result<Option<MintToken>, MintTokenError> {
        Self::validate_profile(profile)?;
        let service = Self::service_name(profile);
        let backend = resolve_secret_backend(home.as_ref())
            .map_err(|_| MintTokenError::KeychainUnavailable)?;
        let Some(raw) = backend
            .read(&service)
            .map_err(|_| MintTokenError::KeychainUnavailable)?
        else {
            return Ok(None);
        };
        let token = Self::decode(&raw)?;
        if token.provenance == MintTokenProvenance::Browser {
            let current = MintAccountIdentity::cached(profile, home.as_ref())?;
            if token.identity.as_ref() != Some(&current) {
                return Err(MintTokenError::AccountMismatch);
            }
        } else if let Some(local_binding) = &token.identity
            && let Ok(current) = MintAccountIdentity::cached(profile, home.as_ref())
            && current != *local_binding
        {
            return Err(MintTokenError::AccountMismatch);
        }
        Ok(Some(token))
    }

    pub fn status(
        profile: &Profile,
        home: impl AsRef<Path>,
        now: DateTime<Utc>,
    ) -> Result<MintTokenStatus, MintTokenError> {
        let Some(token) = Self::read(profile, home)? else {
            return Ok(MintTokenStatus::NotConfigured);
        };
        Ok(Self::classify_status(&token, now))
    }

    /// Returns `true` iff `profile` has an `Active` or non-expired `Imported` inference token.
    /// Missing, expired, mismatched, unsupported, or unreadable tokens return `false`.
    pub fn has_usable_token(profile: &Profile, home: impl AsRef<Path>, now: DateTime<Utc>) -> bool {
        Self::status(profile, home, now)
            .map(|status| status.is_usable())
            .unwrap_or(false)
    }

    pub fn classify_status(token: &MintToken, now: DateTime<Utc>) -> MintTokenStatus {
        if let Some(expiry) = token.expires_at
            && expiry <= now
        {
            return MintTokenStatus::Expired { expires_at: expiry };
        }
        if token.provenance == MintTokenProvenance::Pasted {
            return MintTokenStatus::Imported {
                expires_at: token.expires_at,
            };
        }
        match token.expires_at {
            Some(expiry) => MintTokenStatus::Active { expires_at: expiry },
            None => MintTokenStatus::NotConfigured,
        }
    }

    /// Reads token for launch (`InferenceCredential.environmentToken` in Swift).
    /// Returns `Ok(None)` when absent or when a browser token has expired; returns
    /// `Err(TokenExpired)` when a pasted token has expired.
    pub fn read_for_launch(
        profile: &Profile,
        home: impl AsRef<Path>,
        now: DateTime<Utc>,
    ) -> Result<Option<String>, MintTokenError> {
        Self::validate_profile(profile)?;
        let Some(token) = Self::read(profile, home)? else {
            return Ok(None);
        };
        if let Some(expiry) = token.expires_at
            && expiry <= now
        {
            if token.provenance == MintTokenProvenance::Pasted {
                return Err(MintTokenError::TokenExpired);
            }
            return Ok(None);
        }
        if token.expires_at.is_none() && token.provenance != MintTokenProvenance::Pasted {
            return Err(MintTokenError::InvalidResponse);
        }
        Ok(Some(token.access_token))
    }

    /// CLI status tuple `(status_label, expires_utc)` matching `ClaudockCLI.tokenStatus`.
    /// Never contains token material.
    pub fn cli_status(
        profile: &Profile,
        home: impl AsRef<Path>,
        now: DateTime<Utc>,
    ) -> (&'static str, String) {
        if profile.auth_kind != ProfileAuthKind::Subscription
            || profile.discovery_note.is_some()
            || profile.is_vertex
            || profile.config_directory.is_empty()
        {
            return ("n/a", "-".to_owned());
        }
        match Self::status(profile, home, now) {
            Ok(MintTokenStatus::NotConfigured) => ("none", "-".to_owned()),
            Ok(MintTokenStatus::Active { expires_at }) => (
                "active",
                expires_at.to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
            ),
            Ok(MintTokenStatus::Expired { expires_at }) => (
                "expired",
                expires_at.to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
            ),
            Ok(MintTokenStatus::Imported { expires_at }) => (
                "pasted-unverified",
                expires_at.map_or_else(
                    || "unknown".to_owned(),
                    |dt| dt.to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
                ),
            ),
            Err(_) => ("unavailable", "-".to_owned()),
        }
    }

    pub fn import_token(
        raw: &str,
        profile: &Profile,
        expires_at: Option<DateTime<Utc>>,
        home: impl AsRef<Path>,
    ) -> Result<MintToken, MintTokenError> {
        Self::validate_profile(profile)?;
        let parsed = MintToken::parse_imported(raw, expires_at, None)?;
        let identity = MintAccountIdentity::cached(profile, home.as_ref()).ok();
        let token = MintToken::new(
            parsed.access_token,
            parsed.expires_at,
            identity,
            MintTokenProvenance::Pasted,
        );
        Self::save(&token, profile, home)?;
        Ok(token)
    }

    pub fn save(
        token: &MintToken,
        profile: &Profile,
        home: impl AsRef<Path>,
    ) -> Result<(), MintTokenError> {
        Self::validate_profile(profile)?;
        verify_local_binding(token, profile, home.as_ref())?;
        let data = Self::encode(token)?;
        let service = Self::service_name(profile);
        static SVC_RE: OnceLock<Regex> = OnceLock::new();
        let svc_re = SVC_RE
            .get_or_init(|| Regex::new(r"^Claudock-inference-[a-f0-9]{64}$").expect("valid regex"));
        if !svc_re.is_match(&service) {
            return Err(MintTokenError::KeychainWriteFailed);
        }
        if data.len() > 2016 {
            return Err(MintTokenError::TokenTooLarge);
        }
        let backend = resolve_secret_backend(home.as_ref())
            .map_err(|_| MintTokenError::KeychainWriteFailed)?;
        let _guard = keychain_write_lock()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        verify_local_binding(token, profile, home.as_ref())?;
        backend.write(&service, &data).map_err(|e| match e {
            BackendError::TooLarge => MintTokenError::TokenTooLarge,
            _ => MintTokenError::KeychainWriteFailed,
        })?;
        let readback = backend
            .read(&service)
            .map_err(|_| MintTokenError::KeychainWriteFailed)?
            .ok_or(MintTokenError::KeychainWriteFailed)?;
        let verified = Self::decode(&readback).map_err(|_| MintTokenError::KeychainWriteFailed)?;
        if verified.access_token != token.access_token
            || verified.identity != token.identity
            || verified.provenance != token.provenance
            || !same_expiry(verified.expires_at, token.expires_at)
        {
            return Err(MintTokenError::KeychainWriteFailed);
        }
        verify_local_binding(token, profile, home.as_ref())?;
        Ok(())
    }

    /// Deletes only `Claudock-inference-<64hex>`. Returns `Ok(true)` if an item existed and was deleted,
    /// `Ok(false)` if no item existed.
    pub fn delete(profile: &Profile, home: impl AsRef<Path>) -> Result<bool, MintTokenError> {
        Self::validate_profile(profile)?;
        let service = Self::service_name(profile);
        static SVC_RE: OnceLock<Regex> = OnceLock::new();
        let svc_re = SVC_RE
            .get_or_init(|| Regex::new(r"^Claudock-inference-[a-f0-9]{64}$").expect("valid regex"));
        if !svc_re.is_match(&service) {
            return Err(MintTokenError::KeychainDeleteFailed);
        }
        let backend = resolve_secret_backend(home.as_ref())
            .map_err(|_| MintTokenError::KeychainUnavailable)?;
        let _guard = keychain_write_lock()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let deleted = backend.delete(&service).map_err(|e| match e {
            BackendError::Unavailable => MintTokenError::KeychainUnavailable,
            _ => MintTokenError::KeychainDeleteFailed,
        })?;
        if !deleted {
            return Ok(false);
        }
        if backend.exists(&service).ok() == Some(true) {
            return Err(MintTokenError::KeychainDeleteFailed);
        }
        Ok(true)
    }

    pub fn encode(token: &MintToken) -> Result<Vec<u8>, MintTokenError> {
        if !valid_token(&token.access_token) {
            return Err(MintTokenError::InvalidResponse);
        }
        let expires_secs = match token.expires_at {
            Some(dt) => {
                let secs = dt.timestamp() as f64 + (dt.timestamp_subsec_nanos() as f64) / 1e9;
                if !secs.is_finite() || secs <= 0.0 {
                    return Err(MintTokenError::InvalidResponse);
                }
                Some(secs)
            }
            None => None,
        };
        if token.provenance == MintTokenProvenance::Browser {
            if token.expires_at.is_none() || token.identity.is_none() {
                return Err(MintTokenError::InvalidResponse);
            }
        } else if !MintToken::valid_imported_token(&token.access_token) {
            return Err(MintTokenError::InvalidToken);
        }
        let stored = StoredMintToken {
            version: 2,
            access_token: token.access_token.clone(),
            expires_at: expires_secs,
            identity: token.identity.clone(),
            provenance: Some(token.provenance),
        };
        // Convert through serde_json::Value so keys are sorted alphabetically, matching Swift.
        let val = serde_json::to_value(&stored).map_err(|_| MintTokenError::InvalidResponse)?;
        serde_json::to_vec(&val).map_err(|_| MintTokenError::InvalidResponse)
    }

    pub fn decode(data: &[u8]) -> Result<MintToken, MintTokenError> {
        if data.len() > 8192 {
            return Err(MintTokenError::InvalidResponse);
        }
        let stripped = data.strip_suffix(b"\n").unwrap_or(data);
        let saved: StoredMintToken = match serde_json::from_slice(stripped) {
            Ok(parsed) => parsed,
            Err(_) => {
                let text =
                    std::str::from_utf8(data).map_err(|_| MintTokenError::InvalidResponse)?;
                let hex = text.trim();
                if hex.is_empty()
                    || !hex.len().is_multiple_of(2)
                    || !hex.bytes().all(|b| b.is_ascii_hexdigit())
                {
                    return Err(MintTokenError::InvalidResponse);
                }
                let decoded: Vec<u8> = hex
                    .as_bytes()
                    .as_chunks::<2>()
                    .0
                    .iter()
                    .map(|p| (hex_nibble(p[0]) << 4) | hex_nibble(p[1]))
                    .collect();
                serde_json::from_slice(&decoded).map_err(|_| MintTokenError::InvalidResponse)?
            }
        };
        if (saved.version != 1 && saved.version != 2) || !valid_token(&saved.access_token) {
            return Err(MintTokenError::InvalidResponse);
        }
        let provenance = if saved.version == 1 {
            if !matches!(saved.provenance, None | Some(MintTokenProvenance::Browser)) {
                return Err(MintTokenError::InvalidResponse);
            }
            MintTokenProvenance::Browser
        } else {
            saved.provenance.ok_or(MintTokenError::InvalidResponse)?
        };
        let expires_at = match saved.expires_at {
            Some(secs) => {
                if !secs.is_finite() || secs <= 0.0 {
                    return Err(MintTokenError::InvalidResponse);
                }
                let whole = secs.floor() as i64;
                let nanos = ((secs - whole as f64) * 1e9).round() as u32;
                let dt = if nanos >= 1_000_000_000 {
                    DateTime::from_timestamp(whole + 1, nanos - 1_000_000_000)
                } else {
                    DateTime::from_timestamp(whole, nanos)
                };
                Some(dt.ok_or(MintTokenError::InvalidResponse)?)
            }
            None => None,
        };
        let identity = match saved.identity {
            Some(id) => Some(
                MintAccountIdentity::new(&id.account_uuid, &id.organization_uuid)
                    .map_err(|_| MintTokenError::InvalidResponse)?,
            ),
            None => None,
        };
        if provenance == MintTokenProvenance::Browser {
            if expires_at.is_none() || identity.is_none() {
                return Err(MintTokenError::InvalidResponse);
            }
        } else if !MintToken::valid_imported_token(&saved.access_token) {
            return Err(MintTokenError::InvalidResponse);
        }
        Ok(MintToken {
            access_token: saved.access_token,
            expires_at,
            provenance,
            identity,
        })
    }
}

fn verify_local_binding(
    token: &MintToken,
    profile: &Profile,
    home: &Path,
) -> Result<(), MintTokenError> {
    if token.provenance == MintTokenProvenance::Browser {
        let current = MintAccountIdentity::cached(profile, home)?;
        if token.identity.as_ref() != Some(&current) {
            return Err(MintTokenError::AccountChanged);
        }
    } else if let Some(local_binding) = &token.identity
        && let Ok(current) = MintAccountIdentity::cached(profile, home)
        && current != *local_binding
    {
        return Err(MintTokenError::AccountChanged);
    }
    Ok(())
}

fn same_expiry(first: Option<DateTime<Utc>>, second: Option<DateTime<Utc>>) -> bool {
    match (first, second) {
        (None, None) => true,
        (Some(a), Some(b)) => (a - b).num_milliseconds().abs() < 1,
        _ => false,
    }
}

// ---------------------------------------------------------------------------
// Profile Keychain Items (`Sources/UsageCore/ProfileKeychainItems.swift`)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ProfileKeychainItemKind {
    Login,
    ConsoleKey,
    InferenceToken,
    ApiKey,
    EndpointKey,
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
            ProfileKeychainItemKind::InferenceToken => "Claudock inference token",
            ProfileKeychainItemKind::ApiKey => "Claudock Console API key",
            ProfileKeychainItemKind::EndpointKey => "Claudock third-party endpoint key",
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
                kind: ProfileKeychainItemKind::InferenceToken,
                service: MintTokenStore::service_name(profile),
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
    pub fn lookup(profile: &Profile, home: impl AsRef<Path>) -> ProfileKeychainLookup {
        let all = Self::items(profile);
        let backend = resolve_secret_backend(home.as_ref()).ok();
        let mut existing = Vec::new();
        let mut unchecked = Vec::new();
        for item in all {
            match backend.as_ref().map(|b| b.exists(&item.service)) {
                Some(Ok(true)) => existing.push(item),
                Some(Ok(false)) => {}
                _ => unchecked.push(item),
            }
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

fn hex_nibble(b: u8) -> u8 {
    match b {
        b'0'..=b'9' => b - b'0',
        b'a'..=b'f' => b - b'a' + 10,
        b'A'..=b'F' => b - b'A' + 10,
        _ => 0,
    }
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
    fn mint_token_v1_v2_hex_and_status() {
        let acct = Uuid::new_v4().to_string().to_lowercase();
        let org = Uuid::new_v4().to_string().to_lowercase();
        let now = DateTime::from_timestamp(1_800_000_000, 0).unwrap();

        // v1 browser record (no provenance field).
        let v1 = serde_json::json!({
            "version": 1,
            "accessToken": "sk-ant-oat01-browser-tok",
            "expiresAt": 1_900_000_000.0,
            "identity": {
                "accountUUID": acct,
                "organizationUUID": org
            }
        });
        let v1_bytes = serde_json::to_vec(&v1).unwrap();
        let decoded_v1 = MintTokenStore::decode(&v1_bytes).unwrap();
        assert!(decoded_v1.identity_verified());
        assert_eq!(decoded_v1.provenance, MintTokenProvenance::Browser);
        let v1_status = MintTokenStore::classify_status(&decoded_v1, now);
        assert!(matches!(v1_status, MintTokenStatus::Active { .. }));
        assert!(v1_status.is_usable());
        assert!(!MintTokenStatus::NotConfigured.is_usable());

        // Hex-encoded v1 record.
        let hex = format!("{}\n", hex_lower(&v1_bytes));
        let decoded_hex = MintTokenStore::decode(hex.as_bytes()).unwrap();
        assert_eq!(decoded_hex.access_token(), "sk-ant-oat01-browser-tok");

        // v2 pasted record round-trip.
        let pasted = MintToken::parse_imported(
            "export CLAUDE_CODE_OAUTH_TOKEN='sk-ant-oat01-pasted_ABC.123'",
            Some(now + chrono::Duration::hours(2)),
            None,
        )
        .unwrap();
        assert!(!pasted.identity_verified());
        let encoded = MintTokenStore::encode(&pasted).unwrap();
        let decoded_v2 = MintTokenStore::decode(&encoded).unwrap();
        assert_eq!(decoded_v2.provenance, MintTokenProvenance::Pasted);
        assert_eq!(decoded_v2.access_token(), "sk-ant-oat01-pasted_ABC.123");
        let v2_status = MintTokenStore::classify_status(&decoded_v2, now);
        assert!(matches!(
            v2_status,
            MintTokenStatus::Imported {
                expires_at: Some(_)
            }
        ));
        assert!(v2_status.is_usable());
        let v2_expired =
            MintTokenStore::classify_status(&decoded_v2, now + chrono::Duration::hours(3));
        assert!(matches!(v2_expired, MintTokenStatus::Expired { .. }));
        assert!(!v2_expired.is_usable());
    }

    #[test]
    fn keychain_items_list_and_shell_quote_delete_command() {
        let p = Profile::new("claude-work", "/Users/test/work");
        let items = ProfileKeychainItems::items(&p);
        assert_eq!(items.len(), 5);
        assert_eq!(items[0].kind, ProfileKeychainItemKind::Login);
        assert_eq!(items[1].kind, ProfileKeychainItemKind::ConsoleKey);
        assert_eq!(items[2].kind, ProfileKeychainItemKind::InferenceToken);
        assert_eq!(items[3].kind, ProfileKeychainItemKind::ApiKey);
        assert_eq!(items[4].kind, ProfileKeychainItemKind::EndpointKey);
        assert_eq!(
            ProfileKeychainItems::delete_command("Claude Code-credentials"),
            "security delete-generic-password -s 'Claude Code-credentials'"
        );
        assert_eq!(
            ProfileKeychainItems::delete_command("weird'svc"),
            "security delete-generic-password -s 'weird'\\''svc'"
        );
    }

    #[test]
    fn mint_token_flow_pkce_url_validation_and_finish() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = dir.path().join("alpha");
        fs::create_dir_all(&cfg).unwrap();
        let acct = Uuid::new_v4().to_string().to_lowercase();
        let org = Uuid::new_v4().to_string().to_lowercase();
        fs::write(
            cfg.join(".claude.json"),
            serde_json::json!({
                "oauthAccount": {
                    "accountUuid": acct,
                    "organizationUuid": org,
                }
            })
            .to_string(),
        )
        .unwrap();

        let profile = Profile::new("claude-alpha", cfg.to_string_lossy().into_owned());
        let flow = MintTokenFlow::start(profile.clone(), dir.path()).unwrap();
        let url = reqwest::Url::parse(&flow.authorization_url()).unwrap();
        assert_eq!(url.scheme(), "https");
        assert_eq!(url.host_str(), Some("claude.com"));
        assert_eq!(url.path(), "/cai/oauth/authorize");
        let params: BTreeMap<String, String> = url.query_pairs().into_owned().collect();
        assert_eq!(params.get("code").map(String::as_str), Some("true"));
        assert_eq!(
            params.get("client_id").map(String::as_str),
            Some(MintTokenFlow::CLIENT_ID)
        );
        assert_eq!(
            params.get("scope").map(String::as_str),
            Some("user:inference")
        );
        assert_eq!(
            params.get("code_challenge_method").map(String::as_str),
            Some("S256")
        );
        assert_eq!(params.get("state").map(String::as_str), Some(flow.state()));
        // Verify PKCE S256 challenge matches verifier.
        use sha2::{Digest, Sha256};
        let expected_challenge = base64url_encode(&Sha256::digest(flow.verifier().as_bytes()));
        assert_eq!(
            params.get("code_challenge").map(String::as_str),
            Some(expected_challenge.as_str())
        );

        // Invalid code / state mismatch rejections.
        assert_eq!(
            flow.build_exchange_payload("missing-state"),
            Err(MintTokenError::InvalidCode)
        );
        assert_eq!(
            flow.build_exchange_payload(&format!("#{}", flow.state())),
            Err(MintTokenError::InvalidCode)
        );
        assert_eq!(
            flow.build_exchange_payload("abc#wrong-state"),
            Err(MintTokenError::StateMismatch)
        );

        // Successful exchange & identity verification.
        let now = DateTime::from_timestamp(1_800_000_000, 0).unwrap();
        let response_body = serde_json::json!({
            "access_token": "sk-ant-oat01-minted-browser-token",
            "expires_in": 31_536_000,
            "scope": "user:inference",
            "token_type": "Bearer",
            "account": { "uuid": acct },
            "organization": { "uuid": org },
        });
        let mut saved_token: Option<MintToken> = None;
        let pasted = format!("  auth-code-123#{} \n", flow.state());
        let token = flow
            .finish_with(
                &pasted,
                |p| MintAccountIdentity::cached(p, dir.path()),
                |payload| {
                    assert_eq!(payload["grant_type"], "authorization_code");
                    assert_eq!(payload["code"], "auth-code-123");
                    assert_eq!(payload["code_verifier"], flow.verifier());
                    assert_eq!(payload["state"], flow.state());
                    assert_eq!(payload["expires_in"], 31_536_000);
                    Ok((serde_json::to_vec(&response_body).unwrap(), 200))
                },
                |tok, _| {
                    saved_token = Some(tok.clone());
                    Ok(())
                },
                now,
            )
            .unwrap();
        assert_eq!(token.access_token(), "sk-ant-oat01-minted-browser-token");
        assert!(token.identity_verified());
        assert_eq!(
            token.expires_at,
            Some(now + chrono::Duration::seconds(31_536_000))
        );
        assert_eq!(saved_token.as_ref(), Some(&token));

        // Wrong account UUID -> AccountMismatch.
        let wrong_body = serde_json::json!({
            "access_token": "sk-ant-oat01-minted-browser-token",
            "expires_in": 31_536_000,
            "scope": "user:inference",
            "token_type": "Bearer",
            "account": { "uuid": Uuid::new_v4().to_string() },
            "organization": { "uuid": org },
        });
        let mismatch = flow.finish_with(
            &pasted,
            |p| MintAccountIdentity::cached(p, dir.path()),
            |_| Ok((serde_json::to_vec(&wrong_body).unwrap(), 200)),
            |_, _| panic!("must not save mismatched account"),
            now,
        );
        assert_eq!(mismatch, Err(MintTokenError::AccountMismatch));

        // Broad scope -> InvalidResponse.
        let broad_scope = serde_json::json!({
            "access_token": "sk-ant-oat01-minted-browser-token",
            "expires_in": 31_536_000,
            "scope": "user:inference user:profile",
            "account": { "uuid": acct },
            "organization": { "uuid": org },
        });
        assert_eq!(
            MintToken::parse_response(
                &serde_json::to_vec(&broad_scope).unwrap(),
                now,
                &MintAccountIdentity::new(&acct, &org).unwrap()
            ),
            Err(MintTokenError::InvalidResponse)
        );

        // Non-200 -> ExchangeFailed.
        let failed = flow.finish_with(
            &pasted,
            |p| MintAccountIdentity::cached(p, dir.path()),
            |_| Ok((b"{\"error\":\"invalid_grant\"}".to_vec(), 400)),
            |_, _| panic!("must not save on HTTP error"),
            now,
        );
        assert_eq!(failed, Err(MintTokenError::ExchangeFailed));

        // Identity changes mid-exchange -> AccountChanged.
        let mut calls = 0;
        let other_id = MintAccountIdentity::new(&Uuid::new_v4().to_string(), &org).unwrap();
        let expected_id = MintAccountIdentity::new(&acct, &org).unwrap();
        let changed = flow.finish_with(
            &pasted,
            |_| {
                calls += 1;
                if calls == 1 {
                    Ok(expected_id.clone())
                } else {
                    Ok(other_id.clone())
                }
            },
            |_| Ok((serde_json::to_vec(&response_body).unwrap(), 200)),
            |_, _| panic!("must not save after account change"),
            now,
        );
        assert_eq!(changed, Err(MintTokenError::AccountChanged));
    }
}
