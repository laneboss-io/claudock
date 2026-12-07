use chrono::{DateTime, Duration as ChronoDuration, SecondsFormat, Utc};
use claudock_core::profile::service_name;
use claudock_core::{
    APICreditAmount, APICreditError, APICreditStatus, APICreditStore, APIKeyError, APIKeyStore,
    ClaudeExecutable, ConsoleAPIKey, ConsoleLogin, ConsoleLoginError, CredentialStore,
    EndpointAPIKey, EndpointConfiguration, EndpointError, EndpointKeyError, EndpointKeyStore,
    InferenceTokenPolicy, InferenceTokenPolicyError, LaunchCommand, ManagementError,
    MintTokenError, MintTokenStatus, MintTokenStore, MonitorError, Profile, ProfileAuthKind,
    ProfileKeychainItems, ProfileManager, ProfileStore, ShellIntegration, ShellIntegrationError,
    UsageCache, UsageCacheContents, UsageClient, UsageFetcher, UsageReading, UsageResult,
    VertexConfiguration,
};
use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::ffi::{CStr, CString};
use std::os::raw::c_char;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::time::Duration;

pub const ABI_VERSION: u32 = 1;

fn read_c_str(ptr: *const c_char) -> Result<String, (String, String)> {
    if ptr.is_null() {
        return Err(("invalid_argument".to_owned(), "null argument".to_owned()));
    }
    let text = unsafe { CStr::from_ptr(ptr) }
        .to_str()
        .map_err(|_| ("invalid_argument".to_owned(), "invalid UTF-8".to_owned()))?;
    Ok(text.to_owned())
}

fn to_c_json(value: Value) -> *mut c_char {
    let serialized = value.to_string();
    CString::new(serialized)
        .unwrap_or_else(|_| {
            CString::new(r#"{"err":{"code":"internal","message":"serialization contained NUL"}}"#)
                .expect("static JSON has no NUL")
        })
        .into_raw()
}

fn run_envelope<F>(f: F) -> *mut c_char
where
    F: FnOnce() -> Result<Value, (String, String)>,
{
    match catch_unwind(AssertUnwindSafe(f)) {
        Ok(Ok(value)) => to_c_json(json!({ "ok": value })),
        Ok(Err((code, message))) => to_c_json(json!({
            "err": {
                "code": code,
                "message": message,
            }
        })),
        Err(_) => to_c_json(json!({
            "err": {
                "code": "panic",
                "message": "internal Rust panic",
            }
        })),
    }
}

fn monitor_err(err: MonitorError) -> (String, String) {
    (err.code().to_owned(), err.to_string())
}

fn mgmt_err(err: ManagementError) -> (String, String) {
    (err.code().to_owned(), err.to_string())
}

fn endpoint_err(err: EndpointError) -> (String, String) {
    (err.code().to_owned(), err.to_string())
}

fn api_key_err(err: APIKeyError) -> (String, String) {
    (err.code().to_owned(), err.to_string())
}

fn endpoint_key_err(err: EndpointKeyError) -> (String, String) {
    (err.code().to_owned(), err.to_string())
}

fn console_login_err(err: ConsoleLoginError) -> (String, String) {
    (err.code().to_owned(), err.to_string())
}

fn mint_token_err(err: MintTokenError) -> (String, String) {
    (err.code().to_owned(), err.to_string())
}

fn credit_err(err: APICreditError) -> (String, String) {
    (err.code().to_owned(), err.to_string())
}

fn shell_err(err: ShellIntegrationError) -> (String, String) {
    (err.code().to_owned(), err.to_string())
}

fn policy_err(err: InferenceTokenPolicyError) -> (String, String) {
    (err.code().to_owned(), err.to_string())
}

fn json_err(err: serde_json::Error) -> (String, String) {
    ("invalid_json".to_owned(), err.to_string())
}

fn credit_status_json(st: &APICreditStatus) -> Value {
    json!({
        "balance": st.balance.to_string(),
        "spent": st.spent.to_string(),
        "left": st.left().to_string(),
        "usedPercent": st.used_percent_text(),
        "fraction": st.fraction(),
        "isLow": st.is_low(),
        "leftText": st.left_text(),
        "balanceText": st.balance_text(),
        "usageWindow": st.usage_window(),
        "asOf": st.as_of.to_rfc3339_opts(SecondsFormat::Millis, true),
    })
}

fn mint_status_json(status: &MintTokenStatus) -> Value {
    match status {
        MintTokenStatus::NotConfigured => json!({
            "status": "none",
            "expiresAt": Value::Null,
            "identityVerified": false,
        }),
        MintTokenStatus::Active { expires_at } => json!({
            "status": "active",
            "expiresAt": expires_at.to_rfc3339_opts(SecondsFormat::Secs, true),
            "identityVerified": true,
        }),
        MintTokenStatus::Expired { expires_at } => json!({
            "status": "expired",
            "expiresAt": expires_at.to_rfc3339_opts(SecondsFormat::Secs, true),
            "identityVerified": false,
        }),
        MintTokenStatus::Imported { expires_at } => json!({
            "status": "pasted-unverified",
            "expiresAt": expires_at.map(|dt| dt.to_rfc3339_opts(SecondsFormat::Secs, true)),
            "identityVerified": false,
        }),
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn claudock_abi_version() -> u32 {
    catch_unwind(|| ABI_VERSION).unwrap_or(0)
}

/// # Safety
/// `ptr` must be null or a pointer previously returned by a `claudock_*_json` function
/// and not yet freed.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn claudock_string_free(ptr: *mut c_char) {
    let _ = catch_unwind(AssertUnwindSafe(|| {
        if !ptr.is_null() {
            unsafe {
                drop(CString::from_raw(ptr));
            }
        }
    }));
}

/// # Safety
/// `command` and `config_dir` must be valid NUL-terminated UTF-8 C strings (or null, which returns an error envelope).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn claudock_service_name_json(
    command: *const c_char,
    config_dir: *const c_char,
) -> *mut c_char {
    run_envelope(|| {
        let cmd = read_c_str(command)?;
        let dir = read_c_str(config_dir)?;
        Ok(json!(service_name(&cmd, &dir)))
    })
}

/// # Safety
/// `home` must be a valid NUL-terminated UTF-8 C string (or null, which returns an error envelope).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn claudock_list_profiles_json(home: *const c_char) -> *mut c_char {
    run_envelope(|| {
        let home = read_c_str(home)?;
        let profiles = ProfileStore::load(&home).map_err(monitor_err)?;
        serde_json::to_value(profiles).map_err(json_err)
    })
}

/// # Safety
/// `home` must be a valid NUL-terminated UTF-8 C string (or null, which returns an error envelope).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn claudock_read_usage_cache_json(
    home: *const c_char,
    now_unix_ms: i64,
) -> *mut c_char {
    run_envelope(|| {
        let home = read_c_str(home)?;
        let now = DateTime::from_timestamp_millis(now_unix_ms).unwrap_or_else(Utc::now);
        let contents = UsageCache::read(&home);
        let slack = ChronoDuration::seconds(UsageCache::CLOCK_SLACK_SECS);
        let mut filtered = BTreeMap::new();
        for (service, mut entry) in contents.profiles {
            if entry
                .reading
                .as_ref()
                .is_some_and(|r| r.snapshot.fetched_at > now + slack)
            {
                entry.reading = None;
            }
            entry.retry_at = UsageCache::cooldown(&entry, now);
            if entry.reading.is_some() || entry.retry_at.is_some() {
                filtered.insert(service, entry);
            }
        }
        let result = UsageCacheContents {
            version: 1,
            profiles: filtered,
        };
        serde_json::to_value(result).map_err(json_err)
    })
}

#[derive(Debug, Deserialize)]
struct FetchPassRequest {
    home: String,
    #[serde(default)]
    command: Option<String>,
    #[serde(default, rename = "configDirectory")]
    config_directory: Option<String>,
    #[serde(default)]
    renew: bool,
    #[serde(default, alias = "maxAgeSecs")]
    max_age_secs: Option<u64>,
    #[serde(default, alias = "lockWaitSecs")]
    lock_wait_secs: Option<u64>,
}

/// # Safety
/// `request_json` must be a valid NUL-terminated UTF-8 C string (or null, which returns an error envelope).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn claudock_fetch_usage_pass_json(
    request_json: *const c_char,
) -> *mut c_char {
    run_envelope(|| {
        let raw = read_c_str(request_json)?;
        let req: FetchPassRequest = serde_json::from_str(&raw).map_err(json_err)?;
        let profiles = ProfileStore::load(&req.home).map_err(monitor_err)?;
        let max_age = Duration::from_secs(req.max_age_secs.unwrap_or(180));
        let lock_wait = Duration::from_secs(req.lock_wait_secs.unwrap_or(30));

        let mut fetcher = UsageFetcher::new(&req.home, lock_wait);
        let mut rows = Vec::new();
        for profile in profiles {
            if !profile.supports_subscription_usage() {
                continue;
            }
            if req
                .command
                .as_ref()
                .is_some_and(|cmd| cmd != &profile.command)
            {
                continue;
            }
            if req
                .config_directory
                .as_ref()
                .is_some_and(|dir| dir != &profile.config_directory)
            {
                continue;
            }
            let result = fetcher.reading(&profile, max_age, |p| {
                if req.renew {
                    let (plan, snapshot) = UsageClient::fetch_renewing(p, &req.home)?;
                    Ok(UsageReading::from_snapshot(plan, snapshot))
                } else {
                    let creds = CredentialStore::read(p, &req.home)?;
                    let snapshot = UsageClient::fetch(&creds)?;
                    Ok(UsageReading::from_snapshot(
                        creds.subscription_plan(),
                        snapshot,
                    ))
                }
            });
            let result_json = match result {
                UsageResult::Current(reading) => json!({
                    "kind": "current",
                    "reading": reading,
                }),
                UsageResult::Cached(reading, error) => json!({
                    "kind": "cached",
                    "reading": reading,
                    "error": {
                        "code": error.code(),
                        "message": error.to_string(),
                    },
                }),
                UsageResult::Failed(error) => json!({
                    "kind": "failed",
                    "error": {
                        "code": error.code(),
                        "message": error.to_string(),
                    },
                }),
            };
            rows.push(json!({
                "id": profile.id(),
                "name": profile.name(),
                "command": profile.command,
                "serviceName": CredentialStore::service_name(&profile),
                "result": result_json,
            }));
        }
        fetcher.finish();
        Ok(json!({ "profiles": rows }))
    })
}

// ---------------------------------------------------------------------------
// Profile Mutation FFI Exports
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize)]
struct ProfileAddRequest {
    home: String,
    name: String,
    #[serde(default, rename = "configDirectory")]
    config_directory: Option<String>,
}

/// # Safety
/// `request_json` must be a valid NUL-terminated UTF-8 C string.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn claudock_profile_add_json(request_json: *const c_char) -> *mut c_char {
    run_envelope(|| {
        let req: ProfileAddRequest =
            serde_json::from_str(&read_c_str(request_json)?).map_err(json_err)?;
        let profile = ProfileManager::add(&req.name, req.config_directory.as_deref(), &req.home)
            .map_err(mgmt_err)?;
        serde_json::to_value(profile).map_err(json_err)
    })
}

#[derive(Debug, Deserialize)]
struct ProfileAddAPIKeyRequest {
    home: String,
    name: String,
    #[serde(rename = "apiKey")]
    api_key: String,
    #[serde(default, rename = "configDirectory")]
    config_directory: Option<String>,
}

/// # Safety
/// `request_json` must be a valid NUL-terminated UTF-8 C string.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn claudock_profile_add_api_key_json(
    request_json: *const c_char,
) -> *mut c_char {
    run_envelope(|| {
        let req: ProfileAddAPIKeyRequest =
            serde_json::from_str(&read_c_str(request_json)?).map_err(json_err)?;
        let key = ConsoleAPIKey::parse(&req.api_key).map_err(api_key_err)?;
        let profile = ProfileManager::add_api_key(
            &req.name,
            &key,
            req.config_directory.as_deref(),
            &req.home,
        )
        .map_err(mgmt_err)?;
        serde_json::to_value(profile).map_err(json_err)
    })
}

/// # Safety
/// `request_json` must be a valid NUL-terminated UTF-8 C string.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn claudock_profile_add_console_login_json(
    request_json: *const c_char,
) -> *mut c_char {
    run_envelope(|| {
        let req: ProfileAddRequest =
            serde_json::from_str(&read_c_str(request_json)?).map_err(json_err)?;
        let profile = ProfileManager::add_console_login(
            &req.name,
            req.config_directory.as_deref(),
            &req.home,
        )
        .map_err(mgmt_err)?;
        serde_json::to_value(profile).map_err(json_err)
    })
}

#[derive(Debug, Deserialize)]
struct ProfileAddEndpointRequest {
    home: String,
    name: String,
    #[serde(rename = "baseURL")]
    base_url: String,
    model: String,
    #[serde(default, rename = "behavesAs")]
    behaves_as: Option<String>,
    #[serde(rename = "apiKey")]
    api_key: String,
}

/// # Safety
/// `request_json` must be a valid NUL-terminated UTF-8 C string.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn claudock_profile_add_endpoint_json(
    request_json: *const c_char,
) -> *mut c_char {
    run_envelope(|| {
        let req: ProfileAddEndpointRequest =
            serde_json::from_str(&read_c_str(request_json)?).map_err(json_err)?;
        let endpoint =
            EndpointConfiguration::new(&req.base_url, &req.model, req.behaves_as.as_deref())
                .map_err(endpoint_err)?;
        let key = EndpointAPIKey::parse(&req.api_key).map_err(endpoint_key_err)?;
        let profile =
            ProfileManager::add_endpoint(&req.name, endpoint, &key, &req.home).map_err(mgmt_err)?;
        serde_json::to_value(profile).map_err(json_err)
    })
}

#[derive(Debug, Deserialize)]
struct ProfileAddVertexRequest {
    home: String,
    name: String,
    project: String,
    region: String,
    #[serde(default)]
    adc: Option<String>,
    #[serde(default, rename = "configDirectory")]
    config_directory: Option<String>,
}

/// # Safety
/// `request_json` must be a valid NUL-terminated UTF-8 C string.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn claudock_profile_add_vertex_json(
    request_json: *const c_char,
) -> *mut c_char {
    run_envelope(|| {
        let req: ProfileAddVertexRequest =
            serde_json::from_str(&read_c_str(request_json)?).map_err(json_err)?;
        let vertex =
            VertexConfiguration::new(req.project, req.region, req.adc).map_err(mgmt_err)?;
        let profile = ProfileManager::add_vertex(
            &req.name,
            vertex,
            req.config_directory.as_deref(),
            &req.home,
        )
        .map_err(mgmt_err)?;
        serde_json::to_value(profile).map_err(json_err)
    })
}

/// # Safety
/// `request_json` must be a valid NUL-terminated UTF-8 C string.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn claudock_profile_add_codex_json(
    request_json: *const c_char,
) -> *mut c_char {
    run_envelope(|| {
        let req: ProfileAddRequest =
            serde_json::from_str(&read_c_str(request_json)?).map_err(json_err)?;
        let profile =
            ProfileManager::add_codex(&req.name, req.config_directory.as_deref(), &req.home)
                .map_err(mgmt_err)?;
        serde_json::to_value(profile).map_err(json_err)
    })
}

#[derive(Debug, Deserialize)]
struct ProfileRenameRequest {
    home: String,
    profile: Profile,
    #[serde(rename = "newName")]
    new_name: String,
}

/// # Safety
/// `request_json` must be a valid NUL-terminated UTF-8 C string.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn claudock_profile_rename_json(request_json: *const c_char) -> *mut c_char {
    run_envelope(|| {
        let req: ProfileRenameRequest =
            serde_json::from_str(&read_c_str(request_json)?).map_err(json_err)?;
        let renamed =
            ProfileManager::rename(&req.profile, &req.new_name, &req.home).map_err(mgmt_err)?;
        serde_json::to_value(renamed).map_err(json_err)
    })
}

#[derive(Debug, Deserialize)]
struct ProfileRequest {
    home: String,
    profile: Profile,
}

/// # Safety
/// `request_json` must be a valid NUL-terminated UTF-8 C string.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn claudock_profile_remove_json(request_json: *const c_char) -> *mut c_char {
    run_envelope(|| {
        let req: ProfileRequest =
            serde_json::from_str(&read_c_str(request_json)?).map_err(json_err)?;
        ProfileManager::remove(&req.profile, &req.home).map_err(mgmt_err)?;
        Ok(json!(true))
    })
}

#[derive(Debug, Deserialize)]
struct ProfileSetEndpointRequest {
    home: String,
    profile: Profile,
    #[serde(rename = "baseURL")]
    base_url: String,
    model: String,
    #[serde(default, rename = "behavesAs")]
    behaves_as: Option<String>,
}

/// # Safety
/// `request_json` must be a valid NUL-terminated UTF-8 C string.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn claudock_profile_set_endpoint_json(
    request_json: *const c_char,
) -> *mut c_char {
    run_envelope(|| {
        let req: ProfileSetEndpointRequest =
            serde_json::from_str(&read_c_str(request_json)?).map_err(json_err)?;
        let endpoint =
            EndpointConfiguration::new(&req.base_url, &req.model, req.behaves_as.as_deref())
                .map_err(endpoint_err)?;
        let updated =
            ProfileManager::set_endpoint(endpoint, &req.profile, &req.home).map_err(mgmt_err)?;
        serde_json::to_value(updated).map_err(json_err)
    })
}

#[derive(Debug, Deserialize)]
struct ProfileSetAuthKindRequest {
    home: String,
    profile: Profile,
    #[serde(rename = "authKind")]
    auth_kind: ProfileAuthKind,
    #[serde(default, rename = "apiKey")]
    api_key: Option<String>,
}

/// # Safety
/// `request_json` must be a valid NUL-terminated UTF-8 C string.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn claudock_profile_set_auth_kind_json(
    request_json: *const c_char,
) -> *mut c_char {
    run_envelope(|| {
        let req: ProfileSetAuthKindRequest =
            serde_json::from_str(&read_c_str(request_json)?).map_err(json_err)?;
        let parsed_key = match req.api_key.as_deref() {
            Some(raw) => Some(ConsoleAPIKey::parse(raw).map_err(api_key_err)?),
            None => None,
        };
        let home = req.home.clone();
        let switched =
            ProfileManager::set_auth_kind(req.auth_kind, &req.profile, &req.home, |switched| {
                if let Some(ref key) = parsed_key {
                    APIKeyStore::save(key, switched, &home)?;
                }
                Ok(())
            })
            .map_err(mgmt_err)?;
        serde_json::to_value(switched).map_err(json_err)
    })
}

/// # Safety
/// `home` must be a valid NUL-terminated UTF-8 C string.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn claudock_profile_import_shell_json(home: *const c_char) -> *mut c_char {
    run_envelope(|| {
        let home = read_c_str(home)?;
        let profiles = ProfileManager::import_shell_profiles(&home).map_err(mgmt_err)?;
        serde_json::to_value(profiles).map_err(json_err)
    })
}

// ---------------------------------------------------------------------------
// Secrets & Keychain Inventory FFI Exports
// ---------------------------------------------------------------------------

/// # Safety
/// `request_json` must be a valid NUL-terminated UTF-8 C string.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn claudock_api_key_status_json(request_json: *const c_char) -> *mut c_char {
    run_envelope(|| {
        let req: ProfileRequest =
            serde_json::from_str(&read_c_str(request_json)?).map_err(json_err)?;
        let saved = APIKeyStore::is_saved(&req.profile, &req.home).map_err(api_key_err)?;
        Ok(json!({
            "saved": saved,
            "service": APIKeyStore::service_name(&req.profile),
        }))
    })
}

#[derive(Debug, Deserialize)]
struct KeySaveRequest {
    home: String,
    profile: Profile,
    #[serde(rename = "apiKey")]
    api_key: String,
}

/// # Safety
/// `request_json` must be a valid NUL-terminated UTF-8 C string.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn claudock_api_key_save_json(request_json: *const c_char) -> *mut c_char {
    run_envelope(|| {
        let req: KeySaveRequest =
            serde_json::from_str(&read_c_str(request_json)?).map_err(json_err)?;
        let key = ConsoleAPIKey::parse(&req.api_key).map_err(api_key_err)?;
        APIKeyStore::save(&key, &req.profile, &req.home).map_err(api_key_err)?;
        Ok(json!(true))
    })
}

/// # Safety
/// `request_json` must be a valid NUL-terminated UTF-8 C string.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn claudock_api_key_delete_json(request_json: *const c_char) -> *mut c_char {
    run_envelope(|| {
        let req: ProfileRequest =
            serde_json::from_str(&read_c_str(request_json)?).map_err(json_err)?;
        APIKeyStore::delete(&req.profile, &req.home);
        Ok(json!(true))
    })
}

/// # Safety
/// `request_json` must be a valid NUL-terminated UTF-8 C string.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn claudock_endpoint_key_status_json(
    request_json: *const c_char,
) -> *mut c_char {
    run_envelope(|| {
        let req: ProfileRequest =
            serde_json::from_str(&read_c_str(request_json)?).map_err(json_err)?;
        let saved =
            EndpointKeyStore::is_saved(&req.profile, &req.home).map_err(endpoint_key_err)?;
        Ok(json!({
            "saved": saved,
            "service": EndpointKeyStore::service_name(&req.profile),
        }))
    })
}

/// # Safety
/// `request_json` must be a valid NUL-terminated UTF-8 C string.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn claudock_endpoint_key_save_json(
    request_json: *const c_char,
) -> *mut c_char {
    run_envelope(|| {
        let req: KeySaveRequest =
            serde_json::from_str(&read_c_str(request_json)?).map_err(json_err)?;
        let key = EndpointAPIKey::parse(&req.api_key).map_err(endpoint_key_err)?;
        EndpointKeyStore::save(&key, &req.profile, &req.home).map_err(endpoint_key_err)?;
        Ok(json!(true))
    })
}

/// # Safety
/// `request_json` must be a valid NUL-terminated UTF-8 C string.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn claudock_endpoint_key_delete_json(
    request_json: *const c_char,
) -> *mut c_char {
    run_envelope(|| {
        let req: ProfileRequest =
            serde_json::from_str(&read_c_str(request_json)?).map_err(json_err)?;
        EndpointKeyStore::delete(&req.profile, &req.home);
        Ok(json!(true))
    })
}

/// # Safety
/// `request_json` must be a valid NUL-terminated UTF-8 C string.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn claudock_console_login_status_json(
    request_json: *const c_char,
) -> *mut c_char {
    run_envelope(|| {
        let req: ProfileRequest =
            serde_json::from_str(&read_c_str(request_json)?).map_err(json_err)?;
        let signed_in =
            ConsoleLogin::is_signed_in(&req.profile, &req.home).map_err(console_login_err)?;
        let org = ConsoleLogin::organization_name(&req.profile, &req.home);
        Ok(json!({
            "signedIn": signed_in,
            "organizationName": org,
            "service": ConsoleLogin::keychain_service(&req.profile),
        }))
    })
}

#[derive(Debug, Deserialize)]
struct MintTokenStatusRequest {
    home: String,
    profile: Profile,
    #[serde(default, rename = "nowUnixMs")]
    now_unix_ms: Option<i64>,
}

/// # Safety
/// `request_json` must be a valid NUL-terminated UTF-8 C string.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn claudock_mint_token_status_json(
    request_json: *const c_char,
) -> *mut c_char {
    run_envelope(|| {
        let req: MintTokenStatusRequest =
            serde_json::from_str(&read_c_str(request_json)?).map_err(json_err)?;
        let now = req
            .now_unix_ms
            .and_then(DateTime::from_timestamp_millis)
            .unwrap_or_else(Utc::now);
        let status =
            MintTokenStore::status(&req.profile, &req.home, now).map_err(mint_token_err)?;
        Ok(mint_status_json(&status))
    })
}

#[derive(Debug, Deserialize)]
struct MintTokenImportRequest {
    home: String,
    profile: Profile,
    token: String,
    #[serde(default, rename = "expiresAt")]
    expires_at: Option<String>,
}

/// # Safety
/// `request_json` must be a valid NUL-terminated UTF-8 C string.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn claudock_mint_token_import_json(
    request_json: *const c_char,
) -> *mut c_char {
    run_envelope(|| {
        let req: MintTokenImportRequest =
            serde_json::from_str(&read_c_str(request_json)?).map_err(json_err)?;
        let expiry = match req.expires_at.as_deref() {
            Some(raw) => {
                let dt = DateTime::parse_from_rfc3339(raw)
                    .map(|v| v.with_timezone(&Utc))
                    .map_err(|_| mint_token_err(MintTokenError::InvalidExpiry))?;
                Some(dt)
            }
            None => None,
        };
        let saved = MintTokenStore::import_token(&req.token, &req.profile, expiry, &req.home)
            .map_err(mint_token_err)?;
        let st = MintTokenStore::classify_status(&saved, Utc::now());
        Ok(mint_status_json(&st))
    })
}

/// # Safety
/// `request_json` must be a valid NUL-terminated UTF-8 C string.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn claudock_mint_token_delete_json(
    request_json: *const c_char,
) -> *mut c_char {
    run_envelope(|| {
        let req: ProfileRequest =
            serde_json::from_str(&read_c_str(request_json)?).map_err(json_err)?;
        let deleted = MintTokenStore::delete(&req.profile, &req.home).map_err(mint_token_err)?;
        Ok(json!({
            "deleted": deleted,
            "service": MintTokenStore::service_name(&req.profile),
        }))
    })
}

/// # Safety
/// `request_json` must be a valid NUL-terminated UTF-8 C string.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn claudock_profile_keychain_lookup_json(
    request_json: *const c_char,
) -> *mut c_char {
    run_envelope(|| {
        let req: ProfileRequest =
            serde_json::from_str(&read_c_str(request_json)?).map_err(json_err)?;
        let lookup = ProfileKeychainItems::lookup(&req.profile, &req.home);
        let serialize_items = |items: &[claudock_core::ProfileKeychainItem]| -> Vec<Value> {
            items
                .iter()
                .map(|item| {
                    json!({
                        "kind": item.kind,
                        "service": item.service,
                        "title": item.title(),
                        "deleteCommand": item.delete_command(),
                    })
                })
                .collect()
        };
        Ok(json!({
            "existing": serialize_items(&lookup.existing),
            "unchecked": serialize_items(&lookup.unchecked),
        }))
    })
}

// ---------------------------------------------------------------------------
// Credit Ledger FFI Exports
// ---------------------------------------------------------------------------

/// # Safety
/// `request_json` must be a valid NUL-terminated UTF-8 C string.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn claudock_credit_status_json(request_json: *const c_char) -> *mut c_char {
    run_envelope(|| {
        let req: ProfileRequest =
            serde_json::from_str(&read_c_str(request_json)?).map_err(json_err)?;
        let st = APICreditStore::status(&req.profile, &req.home).map_err(credit_err)?;
        Ok(json!({
            "status": st.as_ref().map(credit_status_json),
        }))
    })
}

#[derive(Debug, Deserialize)]
struct CreditSetBalanceRequest {
    home: String,
    profile: Profile,
    amount: String,
    #[serde(default, rename = "nowUnixMs")]
    now_unix_ms: Option<i64>,
}

/// # Safety
/// `request_json` must be a valid NUL-terminated UTF-8 C string.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn claudock_credit_set_balance_json(
    request_json: *const c_char,
) -> *mut c_char {
    run_envelope(|| {
        let req: CreditSetBalanceRequest =
            serde_json::from_str(&read_c_str(request_json)?).map_err(json_err)?;
        let parsed = APICreditAmount::parse(&req.amount).map_err(credit_err)?;
        let now = req
            .now_unix_ms
            .and_then(DateTime::from_timestamp_millis)
            .unwrap_or_else(Utc::now);
        let st = APICreditStore::set_balance(parsed, &req.profile, &req.home, now)
            .map_err(credit_err)?;
        Ok(credit_status_json(&st))
    })
}

// ---------------------------------------------------------------------------
// Shell Integration FFI Exports
// ---------------------------------------------------------------------------

/// # Safety
/// `home` must be a valid NUL-terminated UTF-8 C string.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn claudock_shell_status_json(home: *const c_char) -> *mut c_char {
    run_envelope(|| {
        let home = read_c_str(home)?;
        let enabled = ShellIntegration::status(&home).map_err(shell_err)?;
        Ok(json!(enabled))
    })
}

#[derive(Debug, Deserialize)]
struct ShellEnableRequest {
    home: String,
    #[serde(rename = "cliPath")]
    cli_path: String,
}

/// # Safety
/// `request_json` must be a valid NUL-terminated UTF-8 C string.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn claudock_shell_enable_json(request_json: *const c_char) -> *mut c_char {
    run_envelope(|| {
        let req: ShellEnableRequest =
            serde_json::from_str(&read_c_str(request_json)?).map_err(json_err)?;
        ShellIntegration::enable(&req.cli_path, &req.home).map_err(shell_err)?;
        Ok(json!(true))
    })
}

/// # Safety
/// `home` must be a valid NUL-terminated UTF-8 C string.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn claudock_shell_disable_json(home: *const c_char) -> *mut c_char {
    run_envelope(|| {
        let home = read_c_str(home)?;
        ShellIntegration::disable(&home).map_err(shell_err)?;
        Ok(json!(true))
    })
}

/// # Safety
/// `home` must be a valid NUL-terminated UTF-8 C string.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn claudock_shell_upgrade_if_enabled_json(
    home: *const c_char,
) -> *mut c_char {
    run_envelope(|| {
        let home = read_c_str(home)?;
        let upgraded = ShellIntegration::upgrade_if_enabled(&home).map_err(shell_err)?;
        Ok(json!(upgraded))
    })
}

// ---------------------------------------------------------------------------
// Inference Token Policy FFI Exports
// ---------------------------------------------------------------------------

/// # Safety
/// `home` must be a valid NUL-terminated UTF-8 C string.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn claudock_require_token_status_json(home: *const c_char) -> *mut c_char {
    run_envelope(|| {
        let home = read_c_str(home)?;
        let required = InferenceTokenPolicy::is_required(&home).map_err(policy_err)?;
        Ok(json!(required))
    })
}

#[derive(Debug, Deserialize)]
struct RequireTokenSetRequest {
    home: String,
    required: bool,
}

/// # Safety
/// `request_json` must be a valid NUL-terminated UTF-8 C string.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn claudock_require_token_set_json(
    request_json: *const c_char,
) -> *mut c_char {
    run_envelope(|| {
        let req: RequireTokenSetRequest =
            serde_json::from_str(&read_c_str(request_json)?).map_err(json_err)?;
        InferenceTokenPolicy::set_required(req.required, &req.home).map_err(policy_err)?;
        Ok(json!(true))
    })
}

// ---------------------------------------------------------------------------
// Launch & Executable Resolution FFI Exports
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize)]
struct ClaudeExecutableRequest {
    home: String,
    #[serde(default, rename = "pathEnv")]
    path_env: Option<String>,
    #[serde(default, rename = "customPath")]
    custom_path: Option<String>,
}

/// # Safety
/// `request_json` must be a valid NUL-terminated UTF-8 C string.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn claudock_claude_executable_json(
    request_json: *const c_char,
) -> *mut c_char {
    run_envelope(|| {
        let req: ClaudeExecutableRequest =
            serde_json::from_str(&read_c_str(request_json)?).map_err(json_err)?;
        let path = ClaudeExecutable::find(
            req.path_env.as_deref(),
            req.custom_path.as_deref(),
            &req.home,
        );
        Ok(json!({ "path": path }))
    })
}

#[derive(Debug, Deserialize)]
struct LaunchScriptRequest {
    profile: Profile,
    executable: String,
    #[serde(default)]
    arguments: Vec<String>,
    #[serde(rename = "workingDirectory")]
    working_directory: String,
}

/// # Safety
/// `request_json` must be a valid NUL-terminated UTF-8 C string.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn claudock_launch_script_json(request_json: *const c_char) -> *mut c_char {
    run_envelope(|| {
        let req: LaunchScriptRequest =
            serde_json::from_str(&read_c_str(request_json)?).map_err(json_err)?;
        let script = LaunchCommand::script(
            &req.profile,
            &req.executable,
            &req.arguments,
            &req.working_directory,
        )
        .map_err(monitor_err)?;
        Ok(json!(script))
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::CString;

    unsafe fn take_json(ptr: *mut c_char) -> Value {
        assert!(!ptr.is_null());
        let text = unsafe { CStr::from_ptr(ptr) }.to_str().unwrap().to_owned();
        unsafe { claudock_string_free(ptr) };
        serde_json::from_str(&text).unwrap()
    }

    #[test]
    fn ffi_abi_and_service_name_and_null_safety() {
        assert_eq!(claudock_abi_version(), 1);
        unsafe { claudock_string_free(std::ptr::null_mut()) };

        let null_err = unsafe {
            take_json(claudock_service_name_json(
                std::ptr::null(),
                std::ptr::null(),
            ))
        };
        assert_eq!(null_err["err"]["code"], "invalid_argument");

        let cmd = CString::new("claude").unwrap();
        let dir = CString::new("/Users/test/.claude").unwrap();
        let ok = unsafe { take_json(claudock_service_name_json(cmd.as_ptr(), dir.as_ptr())) };
        assert_eq!(ok["ok"], "Claude Code-credentials");
    }

    #[test]
    fn ffi_list_profiles_and_read_usage_cache() {
        let dir = tempfile::tempdir().unwrap();
        let home_c = CString::new(dir.path().to_str().unwrap()).unwrap();
        let listed = unsafe { take_json(claudock_list_profiles_json(home_c.as_ptr())) };
        assert_eq!(listed["ok"][0]["command"], "claude");

        let cache = unsafe {
            take_json(claudock_read_usage_cache_json(
                home_c.as_ptr(),
                1_800_000_000_000,
            ))
        };
        assert_eq!(cache["ok"]["version"], 1);
        assert!(cache["ok"]["profiles"].as_object().unwrap().is_empty());
    }

    #[test]
    fn ffi_profile_credit_policy_and_shell_roundtrip() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().to_str().unwrap();

        let add_req = CString::new(json!({"home": home, "name": "work"}).to_string()).unwrap();
        let added = unsafe { take_json(claudock_profile_add_json(add_req.as_ptr())) };
        assert_eq!(added["ok"]["command"], "claude-work");

        let rename_req = CString::new(
            json!({"home": home, "profile": added["ok"], "newName": "studio"}).to_string(),
        )
        .unwrap();
        let renamed = unsafe { take_json(claudock_profile_rename_json(rename_req.as_ptr())) };
        assert_eq!(renamed["ok"]["command"], "claude-studio");

        let con_req = CString::new(json!({"home": home, "name": "con"}).to_string()).unwrap();
        let con = unsafe { take_json(claudock_profile_add_console_login_json(con_req.as_ptr())) };
        assert_eq!(con["ok"]["authKind"], "consoleLogin");

        let set_bal = CString::new(
            json!({"home": home, "profile": con["ok"], "amount": "187.42"}).to_string(),
        )
        .unwrap();
        let bal = unsafe { take_json(claudock_credit_set_balance_json(set_bal.as_ptr())) };
        assert_eq!(bal["ok"]["balanceText"], "$187.42");

        let get_bal =
            CString::new(json!({"home": home, "profile": con["ok"]}).to_string()).unwrap();
        let got = unsafe { take_json(claudock_credit_status_json(get_bal.as_ptr())) };
        assert_eq!(got["ok"]["status"]["leftText"], "$187.42");

        let home_c = CString::new(home).unwrap();
        let pol0 = unsafe { take_json(claudock_require_token_status_json(home_c.as_ptr())) };
        assert_eq!(pol0["ok"], false);
        let pol_set = CString::new(json!({"home": home, "required": true}).to_string()).unwrap();
        let pol1 = unsafe { take_json(claudock_require_token_set_json(pol_set.as_ptr())) };
        assert_eq!(pol1["ok"], true);
        let pol2 = unsafe { take_json(claudock_require_token_status_json(home_c.as_ptr())) };
        assert_eq!(pol2["ok"], true);

        let sh0 = unsafe { take_json(claudock_shell_status_json(home_c.as_ptr())) };
        assert_eq!(sh0["ok"], false);

        // Claude executable & launch script FFI exports.
        let fake_claude = dir.path().join("fake-claude");
        std::fs::write(&fake_claude, "#!/bin/sh\nexit 0\n").unwrap();
        std::fs::set_permissions(
            &fake_claude,
            std::os::unix::fs::PermissionsExt::from_mode(0o755),
        )
        .unwrap();
        let exe_req = CString::new(
            json!({
                "home": home,
                "pathEnv": "/nonexistent",
                "customPath": fake_claude.to_str().unwrap(),
            })
            .to_string(),
        )
        .unwrap();
        let exe_res = unsafe { take_json(claudock_claude_executable_json(exe_req.as_ptr())) };
        assert_eq!(exe_res["ok"]["path"], fake_claude.to_str().unwrap());

        let script_req = CString::new(
            json!({
                "profile": renamed["ok"],
                "executable": "/usr/local/bin/claudock",
                "arguments": ["launch-bound", "id1", "Claude Code-credentials", "run", "--", "-p", "hi"],
                "workingDirectory": home,
            })
            .to_string(),
        )
        .unwrap();
        let script_res = unsafe { take_json(claudock_launch_script_json(script_req.as_ptr())) };
        let script_text = script_res["ok"].as_str().unwrap();
        assert!(script_text.starts_with("#!/bin/zsh\n"));
        assert!(script_text.contains("CLAUDE_CONFIG_DIR="));
        assert!(script_text.contains("'launch-bound'"));
    }
}
