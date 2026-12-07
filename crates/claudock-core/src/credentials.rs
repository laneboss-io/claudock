use crate::MonitorError;
#[cfg(any(target_os = "macos", test))]
use crate::profile::hex_lower;
use crate::profile::{Profile, ProfileStore, namespaced_service, service_name, valid_path};
use chrono::{DateTime, Utc};
use fs2::FileExt;
#[cfg(target_os = "macos")]
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::collections::BTreeMap;
use std::env;
#[cfg(target_os = "macos")]
use std::ffi::CStr;
use std::ffi::CString;
use std::fmt;
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::os::unix::io::RawFd;
use std::path::{Path, PathBuf};
#[cfg(target_os = "macos")]
use std::process::{Command, Stdio};
#[cfg(target_os = "macos")]
use std::sync::OnceLock;
#[cfg(target_os = "macos")]
use std::thread;
#[cfg(target_os = "macos")]
use std::time::{Duration, Instant};
use uuid::Uuid;

pub const CREDENTIAL_SIZE_LIMIT: usize = 1_048_576;

#[cfg(target_os = "macos")]
const SECURITY_STDIN_LIMIT: usize = 4_032;
#[cfg(target_os = "macos")]
pub const KEYCHAIN_WRITE_LIMIT: usize = 131_072;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum SubscriptionPlan {
    Pro,
    Max5x,
    Max20x,
    MaxUnknown,
    TeamPremium,
    TeamUnknown,
    Enterprise,
    Unknown,
}

impl SubscriptionPlan {
    /// Exact match to `Sources/UsageCore/SubscriptionPlan.swift`.
    pub fn classify(
        subscription_type: Option<&str>,
        rate_limit_tier: Option<&str>,
        _seat_tier: Option<&str>,
    ) -> Self {
        match subscription_type {
            Some("max") => match rate_limit_tier {
                Some("default_claude_max_5x") => Self::Max5x,
                Some("default_claude_max_20x") => Self::Max20x,
                _ => Self::MaxUnknown,
            },
            Some("team") if rate_limit_tier == Some("default_claude_max_5x") => Self::TeamPremium,
            Some("team") => Self::TeamUnknown,
            Some("pro") => Self::Pro,
            Some("enterprise") => Self::Enterprise,
            _ => Self::Unknown,
        }
    }

    pub fn display_name(self) -> &'static str {
        match self {
            Self::Pro => "Pro",
            Self::Max5x => "Max 5×",
            Self::Max20x => "Max 20×",
            Self::MaxUnknown => "Max (tier unknown)",
            Self::TeamPremium => "Team Premium",
            Self::TeamUnknown => "Team (tier unknown)",
            Self::Enterprise => "Enterprise",
            Self::Unknown => "Plan unknown",
        }
    }

    pub fn raw_name(self) -> &'static str {
        match self {
            Self::Pro => "pro",
            Self::Max5x => "max5x",
            Self::Max20x => "max20x",
            Self::MaxUnknown => "maxUnknown",
            Self::TeamPremium => "teamPremium",
            Self::TeamUnknown => "teamUnknown",
            Self::Enterprise => "enterprise",
            Self::Unknown => "unknown",
        }
    }

    pub fn from_raw(raw: &str) -> Self {
        match raw {
            "pro" => Self::Pro,
            "max5x" => Self::Max5x,
            "max20x" => Self::Max20x,
            "maxUnknown" => Self::MaxUnknown,
            "teamPremium" => Self::TeamPremium,
            "teamUnknown" => Self::TeamUnknown,
            "enterprise" => Self::Enterprise,
            _ => Self::Unknown,
        }
    }
}

#[derive(Clone, PartialEq)]
pub struct Credentials {
    pub access_token: String,
    pub expires_at: Option<DateTime<Utc>>,
    pub plan: Option<String>,
    pub rate_limit_tier: Option<String>,
    pub seat_tier: Option<String>,
    pub refresh_token: Option<String>,
    pub refresh_token_expires_at: Option<DateTime<Utc>>,
    pub scopes: Vec<String>,
    pub client_id: Option<String>,
}

impl fmt::Debug for Credentials {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Credentials")
            .field("access_token", &"<redacted>")
            .field("expires_at", &self.expires_at)
            .field("plan", &self.plan)
            .field("rate_limit_tier", &self.rate_limit_tier)
            .field("seat_tier", &self.seat_tier)
            .field(
                "refresh_token",
                &self.refresh_token.as_ref().map(|_| "<redacted>"),
            )
            .field("refresh_token_expires_at", &self.refresh_token_expires_at)
            .field("scopes", &self.scopes)
            .field("client_id", &self.client_id)
            .finish()
    }
}

impl Credentials {
    pub fn parse(data: &[u8]) -> Result<Self, MonitorError> {
        let root: Value = serde_json::from_slice(data).map_err(|_| MonitorError::NoCredentials)?;
        let oauth = root
            .get("claudeAiOauth")
            .and_then(Value::as_object)
            .ok_or(MonitorError::NoCredentials)?;
        let access_token = oauth
            .get("accessToken")
            .and_then(Value::as_str)
            .filter(|v| !v.is_empty())
            .ok_or(MonitorError::NoCredentials)?
            .to_owned();
        Ok(Self {
            access_token,
            expires_at: millis_date(oauth.get("expiresAt")),
            plan: string_field(oauth, "subscriptionType"),
            rate_limit_tier: string_field(oauth, "rateLimitTier"),
            seat_tier: string_field(oauth, "seatTier"),
            refresh_token: string_field(oauth, "refreshToken").filter(|v| !v.is_empty()),
            refresh_token_expires_at: millis_date(oauth.get("refreshTokenExpiresAt")),
            scopes: oauth
                .get("scopes")
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(Value::as_str)
                        .map(str::to_owned)
                        .collect()
                })
                .unwrap_or_default(),
            client_id: string_field(oauth, "clientId").filter(|v| !v.is_empty()),
        })
    }

    pub fn subscription_plan(&self) -> SubscriptionPlan {
        SubscriptionPlan::classify(
            self.plan.as_deref(),
            self.rate_limit_tier.as_deref(),
            self.seat_tier.as_deref(),
        )
    }

    pub fn has_same_tokens(&self, other: &Self) -> bool {
        self.access_token == other.access_token && self.refresh_token == other.refresh_token
    }

    pub fn expired(&self, now: DateTime<Utc>) -> bool {
        self.expires_at.is_some_and(|at| at <= now)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CredentialSource {
    #[cfg(target_os = "macos")]
    Keychain {
        service: String,
        account: String,
        keychain_path: Option<PathBuf>,
    },
    /// Per-profile `<config_directory>/.credentials.json` fallback when Keychain item is absent.
    PlaintextFile {
        path: PathBuf,
        device: u64,
        inode: u64,
    },
    /// Multi-item file credential store (`{"version":1,"items":{...}}`, default on Linux or via
    /// `CLAUDOCK_CREDENTIAL_STORE=file:<abs_path>`).
    FileStore {
        path: PathBuf,
        service: String,
        device: u64,
        inode: u64,
    },
}

#[derive(Clone)]
pub struct StoredCredentials {
    pub profile: Profile,
    pub data: Vec<u8>,
    pub source: CredentialSource,
}

impl fmt::Debug for StoredCredentials {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("StoredCredentials")
            .field("profile", &self.profile.command)
            .field("data_len", &self.data.len())
            .field("source", &self.source)
            .finish()
    }
}

impl StoredCredentials {
    pub fn credentials(&self) -> Result<Credentials, MonitorError> {
        Credentials::parse(&self.data)
    }
}

#[cfg(target_os = "macos")]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeychainWriteTier {
    /// Tier 1: `/usr/bin/security -i` with `-X "<hex>"` on stdin (<= 4,032 bytes).
    StdinHex,
    /// Tier 2: `/usr/bin/security -i` with `-w "<escaped>"` on stdin for printable ASCII (<= 4,032 bytes).
    StdinAscii,
    /// Tier 3: `/usr/bin/security add-generic-password -U ... -X <hex>` (up to 128 KiB raw / 256 KiB hex).
    ArgvHex,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct FileStoreDocument {
    version: u32,
    items: BTreeMap<String, String>,
}

pub struct CredentialStore;

impl CredentialStore {
    pub fn service_name(profile: &Profile) -> String {
        service_name(&profile.command, &profile.config_directory)
    }

    pub fn service_suffix(profile: &Profile) -> String {
        ProfileStore::service_suffix(profile)
    }

    pub fn console_login_service(profile: &Profile) -> String {
        ProfileStore::console_login_service(profile)
    }

    pub fn api_key_service(profile: &Profile) -> String {
        namespaced_service(
            "Claudock-apikey-",
            &profile.command,
            &profile.config_directory,
        )
    }

    pub fn endpoint_key_service(profile: &Profile) -> String {
        namespaced_service(
            "Claudock-endpointkey-",
            &profile.command,
            &profile.config_directory,
        )
    }

    pub fn inference_service(profile: &Profile) -> String {
        namespaced_service(
            "Claudock-inference-",
            &profile.command,
            &profile.config_directory,
        )
    }

    pub fn read(profile: &Profile, home: impl AsRef<Path>) -> Result<Credentials, MonitorError> {
        Self::read_stored(profile, home)?.credentials()
    }

    pub fn read_stored(
        profile: &Profile,
        home: impl AsRef<Path>,
    ) -> Result<StoredCredentials, MonitorError> {
        if !profile.config_directory.starts_with('/')
            || profile.config_directory.as_bytes().contains(&0)
        {
            return Err(MonitorError::NoCredentials);
        }
        let service = Self::service_name(profile);

        if let Ok(value) = env::var("CLAUDOCK_CREDENTIAL_STORE")
            && !value.is_empty()
        {
            let path = value.strip_prefix("file:").ok_or_else(|| {
                MonitorError::Unsupported(
                    "unsupported credential store; use file:<absolute path>".to_owned(),
                )
            })?;
            if !valid_path(path) {
                return Err(MonitorError::Unsupported(
                    "credential store file must have an absolute path".to_owned(),
                ));
            }
            return match read_file_store(profile, Path::new(path), &service) {
                Ok(stored) => Ok(stored),
                Err(MonitorError::NoCredentials) => read_plaintext_fallback(profile),
                Err(err) => Err(err),
            };
        }

        #[cfg(target_os = "macos")]
        {
            let _ = home;
            let account = current_username().ok_or(MonitorError::KeychainLocked)?;
            let keychain_path = env::var_os("CLAUDOCK_KEYCHAIN_PATH")
                .filter(|v| !v.is_empty())
                .map(PathBuf::from);
            Self::read_stored_keychain(profile, &account, keychain_path.as_deref())
        }

        #[cfg(not(target_os = "macos"))]
        {
            let path = ProfileStore::directory(home.as_ref()).join("credentials.json");
            match read_file_store(profile, &path, &service) {
                Ok(stored) => Ok(stored),
                Err(MonitorError::NoCredentials) => read_plaintext_fallback(profile),
                Err(err) => Err(err),
            }
        }
    }

    /// Reads an OAuth credential from a specific macOS account and optional temporary `.keychain-db`,
    /// falling back to `<config_dir>/.credentials.json` ONLY on status 44 (item not found).
    #[cfg(target_os = "macos")]
    pub fn read_stored_keychain(
        profile: &Profile,
        account: &str,
        keychain_path: Option<&Path>,
    ) -> Result<StoredCredentials, MonitorError> {
        let account_owned = account.to_owned();
        let kc_owned = keychain_path.map(Path::to_path_buf);
        Self::read_stored_with_security(profile, &account_owned, kc_owned.as_deref(), |service| {
            run_security_read(
                service,
                Duration::from_secs(15),
                &account_owned,
                kc_owned.as_deref(),
            )
        })
    }

    /// Injectable Keychain read boundary so unit tests verify status handling without touching
    /// the real login Keychain.
    #[cfg(target_os = "macos")]
    pub fn read_stored_with_security<F>(
        profile: &Profile,
        account: &str,
        keychain_path: Option<&Path>,
        security_read: F,
    ) -> Result<StoredCredentials, MonitorError>
    where
        F: FnOnce(&str) -> Result<(Vec<u8>, i32), MonitorError>,
    {
        if !profile.config_directory.starts_with('/')
            || profile.config_directory.as_bytes().contains(&0)
        {
            return Err(MonitorError::NoCredentials);
        }
        let service = Self::service_name(profile);
        let (raw, status) = security_read(&service)?;
        if status == 0 {
            let data = Self::decode_stored_json(&raw)?;
            return Ok(StoredCredentials {
                profile: profile.clone(),
                data,
                source: CredentialSource::Keychain {
                    service,
                    account: account.to_owned(),
                    keychain_path: keychain_path.map(Path::to_path_buf),
                },
            });
        }
        if status != 44 {
            return Err(MonitorError::KeychainLocked);
        }
        read_plaintext_fallback(profile)
    }

    /// Writes updated credential bytes back to the exact backend captured in `replacing`.
    /// Callers must hold Claude's shared `.storage-write.lock` for Keychain / plaintext writes.
    pub fn write_stored(data: &[u8], replacing: &StoredCredentials) -> Result<(), MonitorError> {
        if data.len() > CREDENTIAL_SIZE_LIMIT || Credentials::parse(data).is_err() {
            return Err(MonitorError::CredentialWriteFailed);
        }
        match &replacing.source {
            #[cfg(target_os = "macos")]
            CredentialSource::Keychain {
                service,
                account,
                keychain_path,
            } => {
                if service != &Self::service_name(&replacing.profile) {
                    return Err(MonitorError::CredentialChanged);
                }
                Self::update_existing_keychain(
                    data,
                    replacing,
                    service,
                    account,
                    keychain_path.as_deref(),
                )
            }
            CredentialSource::PlaintextFile {
                path,
                device,
                inode,
            } => {
                let expected =
                    Path::new(&replacing.profile.config_directory).join(".credentials.json");
                if path != &expected {
                    return Err(MonitorError::CredentialChanged);
                }
                update_existing_plaintext_file(data, replacing, path, *device, *inode)
            }
            CredentialSource::FileStore {
                path,
                service,
                device,
                inode,
            } => {
                if service != &Self::service_name(&replacing.profile) {
                    return Err(MonitorError::CredentialChanged);
                }
                write_file_store(path, service, data, (*device, *inode), &replacing.data)
            }
        }
    }

    /// Decodes `/usr/bin/security -w` output (plain JSON with at most one trailing `\n`, OR ASCII
    /// hex-encoded JSON) back to the exact stored bytes without re-serializing JSON.
    pub fn decode_stored_json(data: &[u8]) -> Result<Vec<u8>, MonitorError> {
        if data.len() > CREDENTIAL_SIZE_LIMIT * 2 + 2 {
            return Err(MonitorError::NoCredentials);
        }
        let plaintext = data.strip_suffix(b"\n").unwrap_or(data);
        if plaintext.len() <= CREDENTIAL_SIZE_LIMIT && Credentials::parse(plaintext).is_ok() {
            return Ok(plaintext.to_vec());
        }
        let text = std::str::from_utf8(data).map_err(|_| MonitorError::NoCredentials)?;
        let hex = text.trim();
        if hex.is_empty()
            || hex.len() > CREDENTIAL_SIZE_LIMIT * 2
            || !hex.len().is_multiple_of(2)
            || !hex.bytes().all(|b| b.is_ascii_hexdigit())
        {
            return Err(MonitorError::NoCredentials);
        }
        let decoded: Vec<u8> = hex
            .as_bytes()
            .as_chunks::<2>()
            .0
            .iter()
            .map(|pair| (hex_nibble(pair[0]) << 4) | hex_nibble(pair[1]))
            .collect();
        let _ = Credentials::parse(&decoded)?;
        Ok(decoded)
    }

    /// Selects which `/usr/bin/security` write tier will be used for `data` without touching Keychain.
    /// Keeping all writes on `/usr/bin/security` preserves macOS 26 XARA `apple-tool:` partition IDs.
    #[cfg(target_os = "macos")]
    pub fn select_keychain_write_tier(
        data: &[u8],
        account: &str,
        service: &str,
        keychain_path: Option<&Path>,
    ) -> Result<KeychainWriteTier, MonitorError> {
        validate_keychain_selectors(account, service, keychain_path)?;
        if data.len() > KEYCHAIN_WRITE_LIMIT || Credentials::parse(data).is_err() {
            return Err(MonitorError::CredentialWriteFailed);
        }
        if build_security_stdin_hex(data, account, service, keychain_path).is_some() {
            return Ok(KeychainWriteTier::StdinHex);
        }
        if build_security_stdin_ascii(data, account, service, keychain_path).is_some() {
            return Ok(KeychainWriteTier::StdinAscii);
        }
        Ok(KeychainWriteTier::ArgvHex)
    }

    /// Captures the persistent reference of an existing Keychain item using read-only
    /// `SecItemCopyMatching` (`kSecReturnPersistentRef`), without touching the secret value or
    /// triggering UI prompts. Missing item -> `CredentialChanged`.
    #[cfg(target_os = "macos")]
    pub fn existing_keychain_identity(
        service: &str,
        account: &str,
        keychain_path: Option<&Path>,
    ) -> Result<Vec<u8>, MonitorError> {
        validate_keychain_selectors(account, service, keychain_path)?;
        macos_security::existing_keychain_identity(service, account, keychain_path)
    }

    /// Replaces the value of an existing Keychain item via `/usr/bin/security` (3-tier strategy),
    /// preserving the macOS XARA `apple-tool:` partition while enforcing `SecKeychainGetStatus`
    /// fast lock checks, `kSecReturnPersistentRef` identity verification, and pre/post readback.
    #[cfg(target_os = "macos")]
    pub fn update_existing_keychain(
        data: &[u8],
        record: &StoredCredentials,
        service: &str,
        account: &str,
        keychain_path: Option<&Path>,
    ) -> Result<(), MonitorError> {
        validate_keychain_selectors(account, service, keychain_path)?;
        if data.len() > KEYCHAIN_WRITE_LIMIT || Credentials::parse(data).is_err() {
            return Err(MonitorError::CredentialWriteFailed);
        }
        macos_security::require_unlocked_keychain(keychain_path)?;
        let identity = macos_security::existing_keychain_identity(service, account, keychain_path)?;
        let current = reread_keychain_for_write(service, account, keychain_path)?;
        if !same_credential_json(&current, &record.data)
            || macos_security::existing_keychain_identity(service, account, keychain_path)?
                != identity
        {
            return Err(MonitorError::CredentialChanged);
        }

        // Execute the 3-tier `/usr/bin/security` write (never `SecItemUpdate`, which would
        // rewrite XARA ACLAuthorizationPartitionID from `apple-tool:` to `cdhash:<binary>`).
        if let Some(cmd) = build_security_stdin_hex(data, account, service, keychain_path) {
            run_security_stdin(&cmd, Duration::from_secs(5))?;
        } else if let Some(cmd) = build_security_stdin_ascii(data, account, service, keychain_path)
        {
            run_security_stdin(&cmd, Duration::from_secs(5))?;
        } else {
            run_security_argv_hex(
                data,
                account,
                service,
                keychain_path,
                Duration::from_secs(5),
            )?;
        }

        if macos_security::existing_keychain_identity(service, account, keychain_path)? != identity
        {
            return Err(MonitorError::CredentialChanged);
        }
        let saved = reread_keychain_for_write(service, account, keychain_path)?;
        if saved != data
            || macos_security::existing_keychain_identity(service, account, keychain_path)?
                != identity
        {
            return Err(MonitorError::CredentialChanged);
        }
        Ok(())
    }
}

fn hex_nibble(b: u8) -> u8 {
    match b {
        b'0'..=b'9' => b - b'0',
        b'a'..=b'f' => b - b'a' + 10,
        b'A'..=b'F' => b - b'A' + 10,
        _ => 0,
    }
}

fn millis_date(value: Option<&Value>) -> Option<DateTime<Utc>> {
    let millis = value?.as_f64()?;
    if !millis.is_finite() || millis <= 0.0 {
        return None;
    }
    let whole_secs = (millis / 1000.0).floor() as i64;
    let rem_ms = millis - (whole_secs as f64) * 1000.0;
    let nanos = (rem_ms * 1_000_000.0).round() as u32;
    if nanos >= 1_000_000_000 {
        DateTime::from_timestamp(whole_secs + 1, nanos - 1_000_000_000)
    } else {
        DateTime::from_timestamp(whole_secs, nanos)
    }
}

fn string_field(map: &Map<String, Value>, key: &str) -> Option<String> {
    map.get(key).and_then(Value::as_str).map(str::to_owned)
}

#[cfg(target_os = "macos")]
fn same_credential_json(first: &[u8], second: &[u8]) -> bool {
    let Ok(a) = serde_json::from_slice::<Value>(first) else {
        return false;
    };
    let Ok(b) = serde_json::from_slice::<Value>(second) else {
        return false;
    };
    canonical_value(a) == canonical_value(b)
}

#[cfg(target_os = "macos")]
fn canonical_value(value: Value) -> Value {
    match value {
        Value::Number(n) => {
            if let Some(f) = n.as_f64()
                && f.is_finite()
                && f.fract() == 0.0
                && f >= i64::MIN as f64
                && f <= i64::MAX as f64
            {
                Value::from(f as i64)
            } else {
                Value::Number(n)
            }
        }
        Value::Array(items) => Value::Array(items.into_iter().map(canonical_value).collect()),
        Value::Object(map) => Value::Object(
            map.into_iter()
                .map(|(k, v)| (k, canonical_value(v)))
                .collect(),
        ),
        other => other,
    }
}

// ---------------------------------------------------------------------------
// FileStore backend (`{"version":1,"items":{...}}`, Linux default & test env)
// ---------------------------------------------------------------------------

fn read_file_store(
    profile: &Profile,
    path: &Path,
    service: &str,
) -> Result<StoredCredentials, MonitorError> {
    let dir = path
        .parent()
        .ok_or_else(|| MonitorError::Io("credential store path has no parent".to_owned()))?;
    ensure_private_store_dir(dir)?;
    let lock = open_private_lock(&dir.join(".credentials-lock"))?;
    lock.lock_shared().map_err(|_| MonitorError::RefreshBusy)?;
    let result = (|| {
        let file = match OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC)
            .open(path)
        {
            Ok(f) => f,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                return Err(MonitorError::NoCredentials);
            }
            Err(e) => return Err(MonitorError::Io(e.to_string())),
        };
        let metadata = file.metadata()?;
        validate_secret_metadata(&metadata, 16 * CREDENTIAL_SIZE_LIMIT as u64)?;
        let mut data = Vec::new();
        file.take(16 * CREDENTIAL_SIZE_LIMIT as u64 + 1)
            .read_to_end(&mut data)?;
        if data.len() > 16 * CREDENTIAL_SIZE_LIMIT {
            return Err(MonitorError::InvalidResponse);
        }
        let store: FileStoreDocument =
            serde_json::from_slice(&data).map_err(|_| MonitorError::InvalidResponse)?;
        if store.version != 1 || store.items.len() > 10_000 {
            return Err(MonitorError::InvalidResponse);
        }
        let value = store
            .items
            .get(service)
            .ok_or(MonitorError::NoCredentials)?;
        let bytes = value.as_bytes().to_vec();
        if bytes.len() > CREDENTIAL_SIZE_LIMIT {
            return Err(MonitorError::InvalidResponse);
        }
        let _ = Credentials::parse(&bytes)?;
        Ok(StoredCredentials {
            profile: profile.clone(),
            data: bytes,
            source: CredentialSource::FileStore {
                path: path.to_path_buf(),
                service: service.to_owned(),
                device: metadata.dev(),
                inode: metadata.ino(),
            },
        })
    })();
    let _ = lock.unlock();
    result
}

fn write_file_store(
    path: &Path,
    service: &str,
    value: &[u8],
    identity: (u64, u64),
    original: &[u8],
) -> Result<(), MonitorError> {
    if value.len() > CREDENTIAL_SIZE_LIMIT {
        return Err(MonitorError::CredentialWriteFailed);
    }
    let text = std::str::from_utf8(value)
        .map_err(|_| MonitorError::CredentialWriteFailed)?
        .to_owned();
    let dir = path
        .parent()
        .ok_or_else(|| MonitorError::Io("credential store path has no parent".to_owned()))?;
    ensure_private_store_dir(dir)?;
    let lock = open_private_lock(&dir.join(".credentials-lock"))?;
    lock.lock_exclusive()
        .map_err(|_| MonitorError::RefreshBusy)?;
    let result = (|| {
        let file = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC)
            .open(path)
            .map_err(|_| MonitorError::CredentialChanged)?;
        let metadata = file
            .metadata()
            .map_err(|_| MonitorError::CredentialChanged)?;
        validate_secret_metadata(&metadata, 16 * CREDENTIAL_SIZE_LIMIT as u64)
            .map_err(|_| MonitorError::CredentialChanged)?;
        if (metadata.dev(), metadata.ino()) != identity {
            return Err(MonitorError::CredentialChanged);
        }
        let mut current_data = Vec::new();
        file.take(16 * CREDENTIAL_SIZE_LIMIT as u64 + 1)
            .read_to_end(&mut current_data)
            .map_err(|_| MonitorError::CredentialChanged)?;
        let mut store: FileStoreDocument =
            serde_json::from_slice(&current_data).map_err(|_| MonitorError::CredentialChanged)?;
        if store.version != 1 {
            return Err(MonitorError::CredentialChanged);
        }
        if store.items.get(service).map(String::as_bytes) != Some(original) {
            return Err(MonitorError::CredentialChanged);
        }
        if value == original {
            return Ok(());
        }
        store.items.insert(service.to_owned(), text);
        let mut encoded =
            serde_json::to_vec_pretty(&store).map_err(|_| MonitorError::CredentialWriteFailed)?;
        encoded.push(b'\n');
        if encoded.len() > 16 * CREDENTIAL_SIZE_LIMIT {
            return Err(MonitorError::CredentialWriteFailed);
        }
        atomic_replace_file_store(path, &encoded)?;
        // Verify readback under the exclusive lock.
        let verify_bytes = fs::read(path).map_err(|_| MonitorError::CredentialChanged)?;
        let verify: FileStoreDocument =
            serde_json::from_slice(&verify_bytes).map_err(|_| MonitorError::CredentialChanged)?;
        if verify.items.get(service).map(String::as_bytes) != Some(value) {
            return Err(MonitorError::CredentialChanged);
        }
        Ok(())
    })();
    let _ = lock.unlock();
    result
}

fn ensure_private_store_dir(dir: &Path) -> Result<(), MonitorError> {
    fs::create_dir_all(dir)?;
    let meta = fs::symlink_metadata(dir)?;
    if !meta.file_type().is_dir()
        || meta.uid() != unsafe { libc::geteuid() }
        || meta.permissions().mode() & 0o077 != 0
    {
        return Err(MonitorError::Io(
            "credential store directory is unsafe".to_owned(),
        ));
    }
    Ok(())
}

fn open_private_lock(path: &Path) -> Result<File, MonitorError> {
    let file = OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(path)?;
    let meta = file.metadata()?;
    if !meta.is_file() || meta.nlink() != 1 || meta.uid() != unsafe { libc::geteuid() } {
        return Err(MonitorError::Io("credential lock is unsafe".to_owned()));
    }
    file.set_permissions(fs::Permissions::from_mode(0o600))?;
    Ok(file)
}

fn validate_secret_metadata(metadata: &fs::Metadata, limit: u64) -> Result<(), MonitorError> {
    if !metadata.is_file()
        || metadata.nlink() != 1
        || metadata.uid() != unsafe { libc::geteuid() }
        || metadata.len() > limit
        || metadata.permissions().mode() & 0o077 != 0
    {
        return Err(MonitorError::Io("credential file is unsafe".to_owned()));
    }
    Ok(())
}

fn atomic_replace_file_store(path: &Path, data: &[u8]) -> Result<(), MonitorError> {
    let dir = path
        .parent()
        .ok_or_else(|| MonitorError::Io("missing destination parent".to_owned()))?;
    let temp = dir.join(format!(".claudock-credentials-{}.tmp", Uuid::new_v4()));
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(&temp)?;
    let write_res = (|| -> std::io::Result<()> {
        file.write_all(data)?;
        file.set_permissions(fs::Permissions::from_mode(0o600))?;
        file.sync_all()?;
        Ok(())
    })();
    drop(file);
    if let Err(err) = write_res {
        let _ = fs::remove_file(&temp);
        return Err(err.into());
    }
    if fs::symlink_metadata(path).is_err() {
        let _ = fs::remove_file(&temp);
        return Err(MonitorError::CredentialChanged);
    }
    if let Err(err) = fs::rename(&temp, path) {
        let _ = fs::remove_file(&temp);
        return Err(err.into());
    }
    if let Ok(dir_fd) = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_CLOEXEC)
        .open(dir)
    {
        let _ = dir_fd.sync_all();
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Plaintext `<config_dir>/.credentials.json` backend (exact Swift parity)
// ---------------------------------------------------------------------------

fn read_plaintext_fallback(profile: &Profile) -> Result<StoredCredentials, MonitorError> {
    let path = Path::new(&profile.config_directory).join(".credentials.json");
    with_credential_parent(&path, |parent_fd, _, _| {
        let (data, info) = read_credential_file(parent_fd, ".credentials.json")?;
        let _ = Credentials::parse(&data)?;
        Ok(StoredCredentials {
            profile: profile.clone(),
            data,
            source: CredentialSource::PlaintextFile {
                path: path.clone(),
                device: stat_device(&info),
                inode: info.st_ino,
            },
        })
    })
    .map_err(|_| MonitorError::NoCredentials)
}

fn update_existing_plaintext_file(
    data: &[u8],
    record: &StoredCredentials,
    path: &Path,
    device: u64,
    inode: u64,
) -> Result<(), MonitorError> {
    with_credential_parent(path, |parent_fd, parent_path, parent_info| {
        let name = ".credentials.json";
        let validate_current = || -> Result<(), MonitorError> {
            validate_credential_parent(parent_path, &parent_info)?;
            let (current_data, current_info) = read_credential_file(parent_fd, name)?;
            if stat_device(&current_info) != device
                || current_info.st_ino != inode
                || current_data != record.data
            {
                return Err(MonitorError::CredentialChanged);
            }
            Ok(())
        };
        validate_current()?;

        let temp_name = format!(".claudock-credentials-{}.tmp", Uuid::new_v4());
        let temp_c =
            CString::new(temp_name.as_str()).map_err(|_| MonitorError::CredentialWriteFailed)?;
        let name_c = CString::new(name).map_err(|_| MonitorError::CredentialWriteFailed)?;
        let fd = unsafe {
            libc::openat(
                parent_fd,
                temp_c.as_ptr(),
                libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL | libc::O_NOFOLLOW | libc::O_CLOEXEC,
                0o600 as libc::c_uint,
            )
        };
        if fd < 0 {
            return Err(MonitorError::CredentialWriteFailed);
        }

        struct TempGuard {
            fd: RawFd,
            parent_fd: RawFd,
            temp_c: CString,
            remove: bool,
        }
        impl Drop for TempGuard {
            fn drop(&mut self) {
                unsafe {
                    libc::close(self.fd);
                    if self.remove {
                        libc::unlinkat(self.parent_fd, self.temp_c.as_ptr(), 0);
                    }
                }
            }
        }
        let mut guard = TempGuard {
            fd,
            parent_fd,
            temp_c: temp_c.clone(),
            remove: true,
        };

        if unsafe { libc::fchmod(fd, 0o600) } != 0 {
            return Err(MonitorError::CredentialWriteFailed);
        }
        write_all_fd(fd, data).map_err(|_| MonitorError::CredentialWriteFailed)?;
        if unsafe { libc::fsync(fd) } != 0 {
            return Err(MonitorError::CredentialWriteFailed);
        }
        validate_current()?;
        if data == record.data.as_slice() {
            // Preflight write check leaves the existing file's inode and permissions untouched.
            return Ok(());
        }

        #[cfg(target_os = "macos")]
        {
            const RENAME_SWAP: libc::c_uint = 0x0000_0002;
            let rc = unsafe {
                renameatx_np(
                    parent_fd,
                    temp_c.as_ptr(),
                    parent_fd,
                    name_c.as_ptr(),
                    RENAME_SWAP,
                )
            };
            if rc != 0 {
                let err = std::io::Error::last_os_error().raw_os_error().unwrap_or(0);
                return Err(if err == libc::ENOENT {
                    MonitorError::CredentialChanged
                } else {
                    MonitorError::CredentialWriteFailed
                });
            }
            // After SWAP, `temp_name` holds the displaced original file. Preserve it unless
            // verified or rolled back.
            guard.remove = false;
            let (displaced_data, displaced_info) = read_credential_file(parent_fd, &temp_name)?;
            if stat_device(&displaced_info) != device
                || displaced_info.st_ino != inode
                || displaced_data != record.data
            {
                let mut own_info: libc::stat = unsafe { std::mem::zeroed() };
                let mut dest_info: libc::stat = unsafe { std::mem::zeroed() };
                if unsafe { libc::fstat(fd, &mut own_info) } == 0
                    && unsafe {
                        libc::fstatat(
                            parent_fd,
                            name_c.as_ptr(),
                            &mut dest_info,
                            libc::AT_SYMLINK_NOFOLLOW,
                        )
                    } == 0
                    && own_info.st_ino == dest_info.st_ino
                    && own_info.st_dev == dest_info.st_dev
                    && unsafe {
                        renameatx_np(
                            parent_fd,
                            temp_c.as_ptr(),
                            parent_fd,
                            name_c.as_ptr(),
                            RENAME_SWAP,
                        )
                    } == 0
                {
                    guard.remove = true;
                }
                return Err(MonitorError::CredentialChanged);
            }
            guard.remove = true;
        }

        #[cfg(not(target_os = "macos"))]
        {
            let mut existing: libc::stat = unsafe { std::mem::zeroed() };
            if unsafe {
                libc::fstatat(
                    parent_fd,
                    name_c.as_ptr(),
                    &mut existing,
                    libc::AT_SYMLINK_NOFOLLOW,
                )
            } != 0
                || stat_device(&existing) != device
                || existing.st_ino != inode
            {
                return Err(MonitorError::CredentialChanged);
            }
            if unsafe { libc::renameat(parent_fd, temp_c.as_ptr(), parent_fd, name_c.as_ptr()) }
                != 0
            {
                return Err(MonitorError::CredentialWriteFailed);
            }
            guard.remove = false;
        }

        validate_credential_parent(parent_path, &parent_info)?;
        if unsafe { libc::fsync(parent_fd) } != 0 {
            return Err(MonitorError::CredentialWriteFailed);
        }
        Ok(())
    })
}

#[allow(clippy::unnecessary_cast)]
fn stat_device(info: &libc::stat) -> u64 {
    info.st_dev as u64
}

fn with_credential_parent<T, F>(path: &Path, action: F) -> Result<T, MonitorError>
where
    F: FnOnce(RawFd, &Path, libc::stat) -> Result<T, MonitorError>,
{
    let raw_bytes = path.as_os_str().as_bytes();
    if !raw_bytes.starts_with(b"/") || raw_bytes.contains(&0) {
        return Err(MonitorError::CredentialChanged);
    }
    let parent_path = path.parent().ok_or(MonitorError::CredentialChanged)?;
    let canonical = fs::canonicalize(parent_path).map_err(|_| MonitorError::CredentialChanged)?;
    let canonical_c = CString::new(canonical.as_os_str().as_bytes())
        .map_err(|_| MonitorError::CredentialChanged)?;
    let parent_fd = unsafe {
        libc::open(
            canonical_c.as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        )
    };
    if parent_fd < 0 {
        return Err(MonitorError::CredentialWriteFailed);
    }
    struct FdGuard(RawFd);
    impl Drop for FdGuard {
        fn drop(&mut self) {
            unsafe {
                libc::close(self.0);
            }
        }
    }
    let _guard = FdGuard(parent_fd);

    let mut info: libc::stat = unsafe { std::mem::zeroed() };
    if unsafe { libc::fstat(parent_fd, &mut info) } != 0
        || (info.st_mode & libc::S_IFMT) != libc::S_IFDIR
        || info.st_uid != unsafe { libc::geteuid() }
        || (info.st_mode & 0o022) != 0
    {
        return Err(MonitorError::CredentialWriteFailed);
    }
    validate_credential_parent(parent_path, &info)?;
    action(parent_fd, parent_path, info)
}

fn validate_credential_parent(path: &Path, expected: &libc::stat) -> Result<(), MonitorError> {
    let path_c =
        CString::new(path.as_os_str().as_bytes()).map_err(|_| MonitorError::CredentialChanged)?;
    let mut current: libc::stat = unsafe { std::mem::zeroed() };
    if unsafe { libc::stat(path_c.as_ptr(), &mut current) } != 0
        || current.st_dev != expected.st_dev
        || current.st_ino != expected.st_ino
        || current.st_uid != unsafe { libc::geteuid() }
        || (current.st_mode & libc::S_IFMT) != libc::S_IFDIR
        || (current.st_mode & 0o022) != 0
    {
        return Err(MonitorError::CredentialChanged);
    }
    Ok(())
}

fn read_credential_file(
    parent_fd: RawFd,
    name: &str,
) -> Result<(Vec<u8>, libc::stat), MonitorError> {
    let name_c = CString::new(name).map_err(|_| MonitorError::CredentialChanged)?;
    let fd = unsafe {
        libc::openat(
            parent_fd,
            name_c.as_ptr(),
            libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC,
        )
    };
    if fd < 0 {
        return Err(MonitorError::CredentialChanged);
    }
    struct FdGuard(RawFd);
    impl Drop for FdGuard {
        fn drop(&mut self) {
            unsafe {
                libc::close(self.0);
            }
        }
    }
    let _guard = FdGuard(fd);

    let mut before: libc::stat = unsafe { std::mem::zeroed() };
    if unsafe { libc::fstat(fd, &mut before) } != 0
        || (before.st_mode & libc::S_IFMT) != libc::S_IFREG
        || before.st_uid != unsafe { libc::geteuid() }
        || before.st_nlink != 1
        || before.st_size < 0
        || before.st_size as usize > CREDENTIAL_SIZE_LIMIT
    {
        return Err(MonitorError::CredentialChanged);
    }

    let mut data = Vec::with_capacity(before.st_size as usize);
    let mut buffer = [0u8; 16_384];
    loop {
        let count = unsafe { libc::read(fd, buffer.as_mut_ptr().cast(), buffer.len()) };
        if count < 0 {
            let err = std::io::Error::last_os_error().raw_os_error().unwrap_or(0);
            if err == libc::EINTR {
                continue;
            }
            return Err(MonitorError::CredentialWriteFailed);
        }
        if count == 0 {
            break;
        }
        let n = count as usize;
        if data.len() + n > CREDENTIAL_SIZE_LIMIT {
            return Err(MonitorError::CredentialChanged);
        }
        data.extend_from_slice(&buffer[..n]);
    }

    let mut after: libc::stat = unsafe { std::mem::zeroed() };
    let mut linked: libc::stat = unsafe { std::mem::zeroed() };
    if unsafe { libc::fstat(fd, &mut after) } != 0
        || unsafe {
            libc::fstatat(
                parent_fd,
                name_c.as_ptr(),
                &mut linked,
                libc::AT_SYMLINK_NOFOLLOW,
            )
        } != 0
        || after.st_ino != before.st_ino
        || after.st_dev != before.st_dev
        || after.st_size != before.st_size
        || after.st_mtime != before.st_mtime
        || after.st_mtime_nsec != before.st_mtime_nsec
        || linked.st_ino != before.st_ino
        || linked.st_dev != before.st_dev
        || linked.st_nlink != 1
        || data.len() != before.st_size as usize
    {
        return Err(MonitorError::CredentialChanged);
    }
    Ok((data, after))
}

fn write_all_fd(fd: RawFd, data: &[u8]) -> std::io::Result<()> {
    let mut offset = 0;
    while offset < data.len() {
        let count =
            unsafe { libc::write(fd, data.as_ptr().add(offset).cast(), data.len() - offset) };
        if count < 0 {
            let err = std::io::Error::last_os_error();
            if err.raw_os_error() == Some(libc::EINTR) {
                continue;
            }
            return Err(err);
        }
        if count == 0 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::WriteZero,
                "short write",
            ));
        }
        offset += count as usize;
    }
    Ok(())
}

#[cfg(target_os = "macos")]
unsafe extern "C" {
    fn renameatx_np(
        fromfd: libc::c_int,
        from: *const libc::c_char,
        tofd: libc::c_int,
        to: *const libc::c_char,
        flags: libc::c_uint,
    ) -> libc::c_int;
}

// ---------------------------------------------------------------------------
// macOS Keychain helpers (3-tier `/usr/bin/security` write + Security.framework checks)
// ---------------------------------------------------------------------------

#[cfg(target_os = "macos")]
fn current_username() -> Option<String> {
    // Match Foundation's NSUserName() via getpwuid(geteuid()) first, falling back to env vars.
    let euid = unsafe { libc::geteuid() };
    let pw = unsafe { libc::getpwuid(euid) };
    if !pw.is_null() && !unsafe { (*pw).pw_name }.is_null() {
        let cstr = unsafe { CStr::from_ptr((*pw).pw_name) };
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
fn validate_keychain_selectors(
    account: &str,
    service: &str,
    keychain_path: Option<&Path>,
) -> Result<(), MonitorError> {
    static ACCOUNT_RE: OnceLock<Regex> = OnceLock::new();
    static SERVICE_RE: OnceLock<Regex> = OnceLock::new();
    let account_re =
        ACCOUNT_RE.get_or_init(|| Regex::new(r"^[a-zA-Z0-9._-]+$").expect("valid regex"));
    let service_re = SERVICE_RE.get_or_init(|| {
        Regex::new(r"^Claude Code-credentials(?:-[a-f0-9]{8})?$").expect("valid regex")
    });
    if !account_re.is_match(account)
        || !service_re.is_match(service)
        || account.bytes().any(|b| b == 0 || b == b'\n' || b == b'\r')
        || service.bytes().any(|b| b == 0 || b == b'\n' || b == b'\r')
    {
        return Err(MonitorError::CredentialWriteFailed);
    }
    if let Some(path) = keychain_path {
        let bytes = path.as_os_str().as_bytes();
        if !bytes.starts_with(b"/") || bytes.iter().any(|&b| b == 0 || b == b'\n' || b == b'\r') {
            return Err(MonitorError::CredentialWriteFailed);
        }
    }
    Ok(())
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
fn keychain_path_suffix(keychain_path: Option<&Path>) -> Result<String, MonitorError> {
    match keychain_path {
        Some(path) => {
            let text = path.to_str().ok_or(MonitorError::CredentialWriteFailed)?;
            Ok(format!(" \"{}\"\n", escape_security_i_quoted(text)))
        }
        None => Ok("\n".to_owned()),
    }
}

/// Tier 1: `security -i` with `-X "<hex>"` on stdin when total command <= 4,032 bytes.
#[cfg(target_os = "macos")]
fn build_security_stdin_hex(
    data: &[u8],
    account: &str,
    service: &str,
    keychain_path: Option<&Path>,
) -> Option<Vec<u8>> {
    let prefix = format!("add-generic-password -U -a \"{account}\" -s \"{service}\" -X \"");
    let suffix = format!("\"{}", keychain_path_suffix(keychain_path).ok()?);
    let total = prefix
        .len()
        .checked_add(data.len().checked_mul(2)?)?
        .checked_add(suffix.len())?;
    if total > SECURITY_STDIN_LIMIT {
        return None;
    }
    let mut cmd = String::with_capacity(total);
    cmd.push_str(&prefix);
    cmd.push_str(&hex_lower(data));
    cmd.push_str(&suffix);
    Some(cmd.into_bytes())
}

/// Tier 2: `security -i` with `-w "<escaped>"` on stdin for printable ASCII (0x20..=0x7E)
/// when total command <= 4,032 bytes.
#[cfg(target_os = "macos")]
fn build_security_stdin_ascii(
    data: &[u8],
    account: &str,
    service: &str,
    keychain_path: Option<&Path>,
) -> Option<Vec<u8>> {
    if data.is_empty() || !data.iter().all(|&b| (0x20..=0x7E).contains(&b)) {
        return None;
    }
    let text = std::str::from_utf8(data).ok()?;
    let escaped = escape_security_i_quoted(text);
    let prefix = format!("add-generic-password -U -a \"{account}\" -s \"{service}\" -w \"");
    let suffix = format!("\"{}", keychain_path_suffix(keychain_path).ok()?);
    let total = prefix.len() + escaped.len() + suffix.len();
    if total > SECURITY_STDIN_LIMIT {
        return None;
    }
    let mut cmd = String::with_capacity(total);
    cmd.push_str(&prefix);
    cmd.push_str(&escaped);
    cmd.push_str(&suffix);
    Some(cmd.into_bytes())
}

#[cfg(target_os = "macos")]
fn run_security_read(
    service: &str,
    timeout: Duration,
    account: &str,
    keychain_path: Option<&Path>,
) -> Result<(Vec<u8>, i32), MonitorError> {
    let mut command = Command::new("/usr/bin/security");
    command
        .args(["find-generic-password", "-a", account, "-s", service, "-w"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    if let Some(path) = keychain_path {
        command.arg(path);
    }
    let mut child = command.spawn().map_err(|_| MonitorError::KeychainLocked)?;
    let stdout = child.stdout.take().ok_or(MonitorError::KeychainLocked)?;
    let max_read = (CREDENTIAL_SIZE_LIMIT * 2 + 4) as u64;
    let reader = thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = stdout.take(max_read).read_to_end(&mut buf);
        buf
    });

    let deadline = Instant::now() + timeout;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    let _ = reader.join();
                    return Err(MonitorError::KeychainLocked);
                }
                thread::sleep(Duration::from_millis(5));
            }
            Err(_) => {
                let _ = child.kill();
                let _ = child.wait();
                let _ = reader.join();
                return Err(MonitorError::KeychainLocked);
            }
        }
    };
    let output = reader.join().map_err(|_| MonitorError::KeychainLocked)?;
    Ok((output, status.code().unwrap_or(-1)))
}

#[cfg(target_os = "macos")]
fn run_security_stdin(command_bytes: &[u8], timeout: Duration) -> Result<(), MonitorError> {
    let mut child = Command::new("/usr/bin/security")
        .arg("-i")
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|_| MonitorError::CredentialWriteFailed)?;
    let mut stdin = child
        .stdin
        .take()
        .ok_or(MonitorError::CredentialWriteFailed)?;
    let payload = command_bytes.to_vec();
    let writer = thread::spawn(move || -> std::io::Result<()> {
        stdin.write_all(&payload)?;
        stdin.flush()?;
        Ok(())
    });

    let deadline = Instant::now() + timeout;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    let _ = writer.join();
                    return Err(MonitorError::CredentialWriteFailed);
                }
                thread::sleep(Duration::from_millis(5));
            }
            Err(_) => {
                let _ = child.kill();
                let _ = child.wait();
                let _ = writer.join();
                return Err(MonitorError::CredentialWriteFailed);
            }
        }
    };
    let write_ok = writer.join().ok().and_then(Result::ok).is_some();
    if write_ok && status.success() {
        Ok(())
    } else {
        Err(MonitorError::CredentialWriteFailed)
    }
}

/// Tier 3: `/usr/bin/security add-generic-password -U -a <account> -s <service> -X <hex> [kc]`.
#[cfg(target_os = "macos")]
fn run_security_argv_hex(
    data: &[u8],
    account: &str,
    service: &str,
    keychain_path: Option<&Path>,
    timeout: Duration,
) -> Result<(), MonitorError> {
    if data.len() > KEYCHAIN_WRITE_LIMIT {
        return Err(MonitorError::CredentialWriteFailed);
    }
    let hex_payload = hex_lower(data);
    let mut command = Command::new("/usr/bin/security");
    command
        .args([
            "add-generic-password",
            "-U",
            "-a",
            account,
            "-s",
            service,
            "-X",
            &hex_payload,
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    if let Some(path) = keychain_path {
        command.arg(path);
    }
    let mut child = command
        .spawn()
        .map_err(|_| MonitorError::CredentialWriteFailed)?;
    let deadline = Instant::now() + timeout;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(MonitorError::CredentialWriteFailed);
                }
                thread::sleep(Duration::from_millis(5));
            }
            Err(_) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(MonitorError::CredentialWriteFailed);
            }
        }
    };
    if status.success() {
        Ok(())
    } else {
        Err(MonitorError::CredentialWriteFailed)
    }
}

#[cfg(target_os = "macos")]
fn reread_keychain_for_write(
    service: &str,
    account: &str,
    keychain_path: Option<&Path>,
) -> Result<Vec<u8>, MonitorError> {
    let (raw, status) = run_security_read(service, Duration::from_secs(2), account, keychain_path)
        .map_err(|_| MonitorError::CredentialWriteFailed)?;
    if status == 44 {
        return Err(MonitorError::CredentialChanged);
    }
    if status != 0 {
        return Err(MonitorError::CredentialWriteFailed);
    }
    CredentialStore::decode_stored_json(&raw).map_err(|_| MonitorError::CredentialChanged)
}

#[cfg(target_os = "macos")]
mod macos_security {
    use crate::MonitorError;
    use std::ffi::{CString, c_char, c_void};
    use std::os::unix::ffi::OsStrExt;
    use std::path::Path;
    use std::ptr;
    use std::slice;
    use std::sync::Mutex;

    type CFTypeRef = *const c_void;
    type CFAllocatorRef = *const c_void;
    type CFStringRef = *const c_void;
    type CFDataRef = *const c_void;
    type CFArrayRef = *const c_void;
    type CFDictionaryRef = *const c_void;
    type CFBooleanRef = *const c_void;
    type CFIndex = isize;
    type CFTypeID = usize;
    type CFStringEncoding = u32;
    type OSStatus = i32;
    type SecKeychainRef = *mut c_void;
    type SecKeychainStatus = u32;

    const K_CF_STRING_ENCODING_UTF8: CFStringEncoding = 0x0800_0100;
    const ERR_SEC_SUCCESS: OSStatus = 0;
    const ERR_SEC_ITEM_NOT_FOUND: OSStatus = -25300;
    const K_SEC_UNLOCK_STATE_STATUS: SecKeychainStatus = 1;

    static KEYCHAIN_INTERACTION_LOCK: Mutex<()> = Mutex::new(());

    #[link(name = "CoreFoundation", kind = "framework")]
    unsafe extern "C" {
        static kCFBooleanTrue: CFBooleanRef;
        static kCFTypeArrayCallBacks: c_void;
        static kCFTypeDictionaryKeyCallBacks: c_void;
        static kCFTypeDictionaryValueCallBacks: c_void;

        fn CFRelease(cf: CFTypeRef);
        fn CFGetTypeID(cf: CFTypeRef) -> CFTypeID;
        fn CFDataGetTypeID() -> CFTypeID;
        fn CFStringCreateWithBytes(
            alloc: CFAllocatorRef,
            bytes: *const u8,
            num_bytes: CFIndex,
            encoding: CFStringEncoding,
            is_external_representation: u8,
        ) -> CFStringRef;
        fn CFDataGetLength(the_data: CFDataRef) -> CFIndex;
        fn CFDataGetBytePtr(the_data: CFDataRef) -> *const u8;
        fn CFArrayCreate(
            allocator: CFAllocatorRef,
            values: *const *const c_void,
            num_values: CFIndex,
            callbacks: *const c_void,
        ) -> CFArrayRef;
        fn CFDictionaryCreate(
            allocator: CFAllocatorRef,
            keys: *const *const c_void,
            values: *const *const c_void,
            num_values: CFIndex,
            key_callbacks: *const c_void,
            value_callbacks: *const c_void,
        ) -> CFDictionaryRef;
    }

    #[link(name = "Security", kind = "framework")]
    unsafe extern "C" {
        static kSecClass: CFStringRef;
        static kSecClassGenericPassword: CFStringRef;
        static kSecAttrService: CFStringRef;
        static kSecAttrAccount: CFStringRef;
        static kSecMatchLimit: CFStringRef;
        static kSecMatchLimitOne: CFStringRef;
        static kSecMatchSearchList: CFStringRef;
        static kSecReturnPersistentRef: CFStringRef;
        static kSecUseAuthenticationUI: CFStringRef;
        static kSecUseAuthenticationUIFail: CFStringRef;

        fn SecKeychainOpen(path_name: *const c_char, keychain: *mut SecKeychainRef) -> OSStatus;
        fn SecKeychainGetStatus(
            keychain: SecKeychainRef,
            keychain_status: *mut SecKeychainStatus,
        ) -> OSStatus;
        fn SecKeychainGetUserInteractionAllowed(state: *mut u8) -> OSStatus;
        fn SecKeychainSetUserInteractionAllowed(state: u8) -> OSStatus;
        fn SecItemCopyMatching(query: CFDictionaryRef, result: *mut CFTypeRef) -> OSStatus;
    }

    struct CFGuard(CFTypeRef);
    impl Drop for CFGuard {
        fn drop(&mut self) {
            if !self.0.is_null() {
                unsafe {
                    CFRelease(self.0);
                }
            }
        }
    }

    fn cf_string(s: &str) -> Result<CFGuard, MonitorError> {
        let ptr = unsafe {
            CFStringCreateWithBytes(
                ptr::null(),
                s.as_ptr(),
                s.len() as CFIndex,
                K_CF_STRING_ENCODING_UTF8,
                0,
            )
        };
        if ptr.is_null() {
            return Err(MonitorError::CredentialWriteFailed);
        }
        Ok(CFGuard(ptr))
    }

    fn open_keychain(path: Option<&Path>) -> Result<Option<CFGuard>, MonitorError> {
        let Some(path) = path else {
            return Ok(None);
        };
        let path_c = CString::new(path.as_os_str().as_bytes())
            .map_err(|_| MonitorError::CredentialWriteFailed)?;
        let mut kc: SecKeychainRef = ptr::null_mut();
        let status = unsafe { SecKeychainOpen(path_c.as_ptr(), &mut kc) };
        if status != ERR_SEC_SUCCESS || kc.is_null() {
            return Err(MonitorError::CredentialWriteFailed);
        }
        Ok(Some(CFGuard(kc as CFTypeRef)))
    }

    /// Fast lock check via `SecKeychainGetStatus` so `/usr/bin/security` never blocks on an
    /// unlock dialog when the target keychain is locked.
    pub fn require_unlocked_keychain(path: Option<&Path>) -> Result<(), MonitorError> {
        let kc_guard = open_keychain(path)?;
        let kc_ptr = kc_guard
            .as_ref()
            .map_or(ptr::null_mut(), |g| g.0 as SecKeychainRef);
        let mut status: SecKeychainStatus = 0;
        let rc = unsafe { SecKeychainGetStatus(kc_ptr, &mut status) };
        if rc == ERR_SEC_SUCCESS && (status & K_SEC_UNLOCK_STATE_STATUS) != 0 {
            Ok(())
        } else {
            Err(MonitorError::CredentialWriteFailed)
        }
    }

    fn with_keychain_interaction_disabled<T, F>(op: F) -> Result<T, MonitorError>
    where
        F: FnOnce() -> Result<T, MonitorError>,
    {
        let _lock = KEYCHAIN_INTERACTION_LOCK
            .lock()
            .map_err(|_| MonitorError::CredentialWriteFailed)?;
        let mut previous: u8 = 0;
        if unsafe { SecKeychainGetUserInteractionAllowed(&mut previous) } != ERR_SEC_SUCCESS {
            return Err(MonitorError::CredentialWriteFailed);
        }
        struct RestoreGuard(u8);
        impl Drop for RestoreGuard {
            fn drop(&mut self) {
                unsafe {
                    let _ = SecKeychainSetUserInteractionAllowed(self.0);
                }
            }
        }
        let _restore = RestoreGuard(previous);
        if unsafe { SecKeychainSetUserInteractionAllowed(0) } != ERR_SEC_SUCCESS {
            return Err(MonitorError::CredentialWriteFailed);
        }
        op()
    }

    /// Reference-only lookup (`kSecReturnPersistentRef`) that never decrypts secret data and
    /// never triggers UI prompts. Missing item -> `CredentialChanged`.
    pub fn existing_keychain_identity(
        service: &str,
        account: &str,
        keychain_path: Option<&Path>,
    ) -> Result<Vec<u8>, MonitorError> {
        with_keychain_interaction_disabled(|| {
            let service_cf = cf_string(service)?;
            let account_cf = cf_string(account)?;
            let kc_guard = open_keychain(keychain_path)?;
            let search_list_guard = if let Some(kc) = &kc_guard {
                let values = [kc.0];
                let arr = unsafe {
                    CFArrayCreate(ptr::null(), values.as_ptr(), 1, &kCFTypeArrayCallBacks)
                };
                if arr.is_null() {
                    return Err(MonitorError::CredentialWriteFailed);
                }
                Some(CFGuard(arr))
            } else {
                None
            };

            let mut keys: Vec<*const c_void> = Vec::with_capacity(7);
            let mut vals: Vec<*const c_void> = Vec::with_capacity(7);
            unsafe {
                keys.push(kSecClass);
                vals.push(kSecClassGenericPassword);
                keys.push(kSecAttrService);
                vals.push(service_cf.0);
                keys.push(kSecAttrAccount);
                vals.push(account_cf.0);
                keys.push(kSecMatchLimit);
                vals.push(kSecMatchLimitOne);
                keys.push(kSecReturnPersistentRef);
                vals.push(kCFBooleanTrue);
                keys.push(kSecUseAuthenticationUI);
                vals.push(kSecUseAuthenticationUIFail);
                if let Some(list) = &search_list_guard {
                    keys.push(kSecMatchSearchList);
                    vals.push(list.0);
                }
            }

            let dict = unsafe {
                CFDictionaryCreate(
                    ptr::null(),
                    keys.as_ptr(),
                    vals.as_ptr(),
                    keys.len() as CFIndex,
                    &kCFTypeDictionaryKeyCallBacks,
                    &kCFTypeDictionaryValueCallBacks,
                )
            };
            if dict.is_null() {
                return Err(MonitorError::CredentialWriteFailed);
            }
            let _dict_guard = CFGuard(dict);

            let mut result: CFTypeRef = ptr::null();
            let status = unsafe { SecItemCopyMatching(dict, &mut result) };
            let _result_guard = CFGuard(result);

            if status == ERR_SEC_ITEM_NOT_FOUND {
                return Err(MonitorError::CredentialChanged);
            }
            if status != ERR_SEC_SUCCESS || result.is_null() {
                return Err(MonitorError::CredentialWriteFailed);
            }
            let is_data = unsafe { CFGetTypeID(result) == CFDataGetTypeID() };
            if !is_data {
                return Err(MonitorError::CredentialWriteFailed);
            }
            let len = unsafe { CFDataGetLength(result) };
            if len <= 0 {
                return Err(MonitorError::CredentialWriteFailed);
            }
            let ptr = unsafe { CFDataGetBytePtr(result) };
            if ptr.is_null() {
                return Err(MonitorError::CredentialWriteFailed);
            }
            Ok(unsafe { slice::from_raw_parts(ptr, len as usize) }.to_vec())
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ORIGINAL: &[u8] = br#"{"claudeAiOauth":{"accessToken":"fixture-old-access","refreshToken":"fixture-old-refresh","expiresAt":1789000000000,"scopes":["user:profile"],"unknownOauthField":{"preserve":true}},"otherProvider":{"keep":"synthetic"},"unknownRoot":[1,2]}"#;
    const RENEWED: &[u8] = br#"{"claudeAiOauth":{"accessToken":"fixture-new-access","refreshToken":"fixture-new-refresh","expiresAt":1789003600000,"scopes":["user:profile"],"unknownOauthField":{"preserve":true}},"otherProvider":{"keep":"synthetic"},"unknownRoot":[1,2]}"#;

    #[test]
    fn subscription_plan_classification_matches_swift() {
        assert_eq!(
            SubscriptionPlan::classify(Some("pro"), None, None),
            SubscriptionPlan::Pro
        );
        assert_eq!(
            SubscriptionPlan::classify(Some("max"), Some("default_claude_max_5x"), None),
            SubscriptionPlan::Max5x
        );
        assert_eq!(
            SubscriptionPlan::classify(Some("max"), Some("default_claude_max_20x"), None),
            SubscriptionPlan::Max20x
        );
        assert_eq!(
            SubscriptionPlan::classify(Some("max"), Some("other"), None),
            SubscriptionPlan::MaxUnknown
        );
        assert_eq!(
            SubscriptionPlan::classify(Some("team"), Some("default_claude_max_5x"), None),
            SubscriptionPlan::TeamPremium
        );
        assert_eq!(
            SubscriptionPlan::classify(Some("team"), None, None),
            SubscriptionPlan::TeamUnknown
        );
        assert_eq!(
            SubscriptionPlan::classify(Some("enterprise"), None, None),
            SubscriptionPlan::Enterprise
        );
        assert_eq!(
            SubscriptionPlan::classify(None, None, None),
            SubscriptionPlan::Unknown
        );
        assert_eq!(SubscriptionPlan::Max20x.display_name(), "Max 20×");
        assert_eq!(SubscriptionPlan::Max5x.display_name(), "Max 5×");
        assert_eq!(SubscriptionPlan::TeamPremium.display_name(), "Team Premium");
    }

    #[test]
    fn decode_stored_json_preserves_exact_bytes_and_decodes_hex() {
        let mut with_nl = ORIGINAL.to_vec();
        with_nl.push(b'\n');
        assert_eq!(
            CredentialStore::decode_stored_json(&with_nl).unwrap(),
            ORIGINAL
        );

        // If the stored value itself ends with \n, security prints \n\n -> preserve one \n.
        let mut with_two_nl = with_nl.clone();
        with_two_nl.push(b'\n');
        assert_eq!(
            CredentialStore::decode_stored_json(&with_two_nl).unwrap(),
            with_nl
        );

        // Hex-encoded JSON with trailing newline.
        let mut hex = hex_lower(&with_nl).into_bytes();
        hex.push(b'\n');
        assert_eq!(CredentialStore::decode_stored_json(&hex).unwrap(), with_nl);
    }

    #[test]
    fn plaintext_file_renewal_and_guards() {
        let dir = tempfile::tempdir().unwrap();
        fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o700)).unwrap();
        let file = dir.path().join(".credentials.json");
        fs::write(&file, ORIGINAL).unwrap();
        fs::set_permissions(&file, fs::Permissions::from_mode(0o640)).unwrap();
        let profile = Profile::new("claude-fixture", dir.path().to_string_lossy());

        let record = read_plaintext_fallback(&profile).unwrap();
        let before = fs::symlink_metadata(&file).unwrap();

        // Preflight write with identical bytes keeps inode and permissions untouched.
        CredentialStore::write_stored(&record.data, &record).unwrap();
        let after_preflight = fs::symlink_metadata(&file).unwrap();
        assert_eq!(before.ino(), after_preflight.ino());
        assert_eq!(
            before.permissions().mode(),
            after_preflight.permissions().mode()
        );

        // Real renewal atomically swaps to a new 0600 inode.
        CredentialStore::write_stored(RENEWED, &record).unwrap();
        let after = fs::symlink_metadata(&file).unwrap();
        assert_ne!(before.ino(), after.ino());
        assert_eq!(after.permissions().mode() & 0o777, 0o600);
        assert_eq!(fs::read(&file).unwrap(), RENEWED);

        // Deleting the file fails with CredentialChanged and never recreates it.
        let record2 = read_plaintext_fallback(&profile).unwrap();
        fs::remove_file(&file).unwrap();
        assert_eq!(
            CredentialStore::write_stored(ORIGINAL, &record2),
            Err(MonitorError::CredentialChanged)
        );
        assert!(!file.exists());
    }

    #[test]
    fn plaintext_file_rejects_symlink_hardlink_and_shared_parent() {
        let dir = tempfile::tempdir().unwrap();
        fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o700)).unwrap();
        let file = dir.path().join(".credentials.json");
        fs::write(&file, ORIGINAL).unwrap();
        let profile = Profile::new("claude-fixture", dir.path().to_string_lossy());
        let record = read_plaintext_fallback(&profile).unwrap();

        // Hardlink refused.
        let alias = dir.path().join("alias");
        fs::hard_link(&file, &alias).unwrap();
        assert!(read_plaintext_fallback(&profile).is_err());
        assert!(CredentialStore::write_stored(RENEWED, &record).is_err());
        fs::remove_file(&alias).unwrap();

        // Shared writable parent refused.
        fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o770)).unwrap();
        assert!(read_plaintext_fallback(&profile).is_err());
        assert!(CredentialStore::write_stored(RENEWED, &record).is_err());
        fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o700)).unwrap();

        // Symlink refused.
        let actual = dir.path().join("actual");
        fs::rename(&file, &actual).unwrap();
        std::os::unix::fs::symlink(&actual, &file).unwrap();
        assert!(read_plaintext_fallback(&profile).is_err());
        assert!(CredentialStore::write_stored(RENEWED, &record).is_err());
        assert_eq!(fs::read(&actual).unwrap(), ORIGINAL);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn only_status_44_allows_plaintext_fallback_and_malformed_keychain_never_falls_back() {
        let dir = tempfile::tempdir().unwrap();
        fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o700)).unwrap();
        fs::write(dir.path().join(".credentials.json"), ORIGINAL).unwrap();
        let profile = Profile::new("claude-fixture", dir.path().to_string_lossy());

        for status in [1, 36, 51, -25293] {
            assert_eq!(
                CredentialStore::read_stored_with_security(&profile, "tester", None, |_| {
                    Ok((Vec::new(), status))
                })
                .unwrap_err(),
                MonitorError::KeychainLocked
            );
        }
        for bad in [b"not-json".as_slice(), b"7b0", b"GG", b""] {
            assert_eq!(
                CredentialStore::read_stored_with_security(&profile, "tester", None, |_| {
                    Ok((bad.to_vec(), 0))
                })
                .unwrap_err(),
                MonitorError::NoCredentials
            );
        }
        let fallback = CredentialStore::read_stored_with_security(&profile, "tester", None, |_| {
            Ok((Vec::new(), 44))
        })
        .unwrap();
        assert_eq!(fallback.data, ORIGINAL);
    }
}
