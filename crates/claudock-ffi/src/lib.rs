use chrono::{DateTime, Duration as ChronoDuration, FixedOffset, SecondsFormat, Utc};
use claudock_core::profile::service_name;
use claudock_core::{
    APICreditAmount, APICreditError, APICreditStatus, APICreditStore, APIKeyError, APIKeyStore,
    AccountAvailability, CalendarTimeZone, ClaudeExecutable, ConsoleAPIKey, ConsoleLogin,
    ConsoleLoginError, CredentialStore, EndpointAPIKey, EndpointConfiguration, EndpointError,
    EndpointKeyError, EndpointKeyStore, InferenceTokenPolicy, InferenceTokenPolicyError,
    LaunchCommand, ManagementError, MintTokenError, MintTokenFlow, MintTokenStatus, MintTokenStore,
    MonitorError, Profile, ProfileAuthKind, ProfileKeychainItems, ProfileManager, ProfileStore,
    SessionAnalytics, SessionAnalyticsCache, SharedProfileWorkspace, SharedWorkspaceSyncOptions,
    ShellIntegration, ShellIntegrationError, UsageCache, UsageCacheContents, UsageClient,
    UsageFetcher, UsageReading, UsageResult, VertexConfiguration,
};
use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashMap};
use std::ffi::{CStr, CString};
use std::os::raw::c_char;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;
use uuid::Uuid;

pub const ABI_VERSION: u32 = 1;

static ANALYTICS_CACHES: OnceLock<Mutex<HashMap<String, Arc<SessionAnalyticsCache>>>> =
    OnceLock::new();
static MINT_FLOWS: OnceLock<Mutex<Vec<(String, MintTokenFlow)>>> = OnceLock::new();
static USAGE_FETCHERS: OnceLock<Mutex<HashMap<String, Arc<Mutex<UsageFetcher>>>>> = OnceLock::new();

fn analytics_caches() -> &'static Mutex<HashMap<String, Arc<SessionAnalyticsCache>>> {
    ANALYTICS_CACHES.get_or_init(|| Mutex::new(HashMap::new()))
}

fn mint_flows() -> &'static Mutex<Vec<(String, MintTokenFlow)>> {
    MINT_FLOWS.get_or_init(|| Mutex::new(Vec::new()))
}

fn usage_fetchers() -> &'static Mutex<HashMap<String, Arc<Mutex<UsageFetcher>>>> {
    USAGE_FETCHERS.get_or_init(|| Mutex::new(HashMap::new()))
}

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

fn monitor_error_json(err: &MonitorError) -> Value {
    let mut obj = serde_json::Map::new();
    obj.insert("code".to_owned(), json!(err.code()));
    obj.insert("message".to_owned(), json!(err.to_string()));
    match err {
        MonitorError::RateLimited(Some(at)) => {
            obj.insert(
                "retryAt".to_owned(),
                json!(at.to_rfc3339_opts(SecondsFormat::Millis, true)),
            );
        }
        MonitorError::Server(status) => {
            obj.insert("statusCode".to_owned(), json!(*status));
        }
        _ => {}
    }
    Value::Object(obj)
}

fn usage_result_json(result: UsageResult) -> Value {
    match result {
        UsageResult::Current(reading) => json!({
            "kind": "current",
            "reading": reading,
        }),
        UsageResult::Cached(reading, error) => json!({
            "kind": "cached",
            "reading": reading,
            "error": monitor_error_json(&error),
        }),
        UsageResult::Failed(error) => json!({
            "kind": "failed",
            "error": monitor_error_json(&error),
        }),
    }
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
            let result_json = usage_result_json(result);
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

#[derive(Debug, Deserialize)]
struct UsageFetcherStartRequest {
    home: String,
    #[serde(default, rename = "lockWaitSecs", alias = "lock_wait_secs")]
    lock_wait_secs: Option<u64>,
}

/// # Safety
/// `request_json` must be a valid NUL-terminated UTF-8 C string.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn claudock_usage_fetcher_start_json(
    request_json: *const c_char,
) -> *mut c_char {
    run_envelope(|| {
        let req: UsageFetcherStartRequest =
            serde_json::from_str(&read_c_str(request_json)?).map_err(json_err)?;
        let lock_wait = Duration::from_secs(req.lock_wait_secs.unwrap_or(2));
        let fetcher = UsageFetcher::new(&req.home, lock_wait);
        let id = Uuid::new_v4().to_string();
        let mut map = usage_fetchers().lock().unwrap_or_else(|e| e.into_inner());
        if map.len() >= 32
            && let Some(stale) = map.keys().next().cloned()
        {
            map.remove(&stale);
        }
        map.insert(id.clone(), Arc::new(Mutex::new(fetcher)));
        Ok(json!({ "fetcherId": id }))
    })
}

/// # Safety
/// `fetcher_id` must be a valid NUL-terminated UTF-8 C string.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn claudock_usage_fetcher_finish_json(
    fetcher_id: *const c_char,
) -> *mut c_char {
    run_envelope(|| {
        let id = read_c_str(fetcher_id)?;
        let removed = usage_fetchers()
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&id);
        if let Some(handle) = removed {
            handle.lock().unwrap_or_else(|e| e.into_inner()).finish();
        }
        Ok(json!(true))
    })
}

fn default_true() -> bool {
    true
}

#[derive(Debug, Deserialize)]
struct ReadAccountRequest {
    home: String,
    profile: Profile,
    #[serde(default, rename = "fetcherId")]
    fetcher_id: Option<String>,
    #[serde(default = "default_true")]
    renew: bool,
    #[serde(default, rename = "maxAgeSecs", alias = "max_age_secs")]
    max_age_secs: Option<u64>,
    #[serde(default, rename = "lockWaitSecs", alias = "lock_wait_secs")]
    lock_wait_secs: Option<u64>,
}

/// # Safety
/// `request_json` must be a valid NUL-terminated UTF-8 C string.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn claudock_read_account_json(request_json: *const c_char) -> *mut c_char {
    run_envelope(|| {
        let req: ReadAccountRequest =
            serde_json::from_str(&read_c_str(request_json)?).map_err(json_err)?;
        let profile = &req.profile;

        if let Some(ref note) = profile.discovery_note {
            return Ok(json!({
                "error": monitor_error_json(&MonitorError::Unsupported(note.clone())),
            }));
        }
        if profile.is_vertex {
            return Ok(json!({
                "error": monitor_error_json(&MonitorError::Unsupported(
                    "Vertex AI · billed through Google Cloud. Claude subscription limits do not apply.".to_owned()
                )),
            }));
        }
        if profile.auth_kind.is_endpoint() || profile.auth_kind == ProfileAuthKind::Codex {
            return Ok(json!({}));
        }
        if profile.auth_kind.tracks_credit() {
            let organization = if profile.auth_kind == ProfileAuthKind::ConsoleLogin {
                ConsoleLogin::organization_name(profile, &req.home)
            } else {
                None
            };
            return match APICreditStore::status(profile, &req.home) {
                Ok(credit) => Ok(json!({
                    "credit": credit.as_ref().map(credit_status_json),
                    "organization": organization,
                })),
                Err(err) => Ok(json!({
                    "creditError": err.to_string(),
                    "organization": organization,
                })),
            };
        }

        let max_age = Duration::from_secs(req.max_age_secs.unwrap_or(0));
        let lock_wait = Duration::from_secs(req.lock_wait_secs.unwrap_or(2));
        let fetch_fn = |p: &Profile| {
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
        };

        let existing_fetcher = req.fetcher_id.as_deref().and_then(|id| {
            usage_fetchers()
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .get(id)
                .cloned()
        });
        let usage = if let Some(handle) = existing_fetcher {
            handle
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .reading(profile, max_age, fetch_fn)
        } else {
            let mut one_shot = UsageFetcher::new(&req.home, lock_wait);
            let res = one_shot.reading(profile, max_age, fetch_fn);
            one_shot.finish();
            res
        };

        let plan = if matches!(usage, UsageResult::Failed(_)) {
            CredentialStore::read(profile, &req.home)
                .ok()
                .map(|c| c.subscription_plan().raw_name().to_owned())
        } else {
            None
        };
        let has_inference_token = match &usage {
            UsageResult::Failed(err) | UsageResult::Cached(_, err)
                if profile.auth_kind == ProfileAuthKind::Subscription
                    && AccountAvailability::needs_sign_in(err) =>
            {
                MintTokenStore::has_usable_token(profile, &req.home, Utc::now())
            }
            _ => false,
        };
        let email = ProfileStore::email(profile, &req.home);
        Ok(json!({
            "email": email,
            "plan": plan,
            "usage": usage_result_json(usage),
            "hasInferenceToken": has_inference_token,
        }))
    })
}

#[derive(Debug, Deserialize)]
struct CredentialDetailsRequest {
    home: String,
    profile: Profile,
    #[serde(default = "default_true", rename = "includePlan")]
    include_plan: bool,
}

/// # Safety
/// `request_json` must be a valid NUL-terminated UTF-8 C string.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn claudock_credential_details_json(
    request_json: *const c_char,
) -> *mut c_char {
    run_envelope(|| {
        let req: CredentialDetailsRequest =
            serde_json::from_str(&read_c_str(request_json)?).map_err(json_err)?;
        let email = ProfileStore::email(&req.profile, &req.home);
        let plan = if req.include_plan {
            CredentialStore::read(&req.profile, &req.home)
                .ok()
                .map(|c| c.subscription_plan().raw_name().to_owned())
        } else {
            None
        };
        Ok(json!({
            "email": email,
            "plan": plan,
        }))
    })
}

// ---------------------------------------------------------------------------
// Session Analytics FFI Exports
// ---------------------------------------------------------------------------

/// # Safety
/// `home` must be a valid NUL-terminated UTF-8 C string.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn claudock_analytics_default_cache_path_json(
    home: *const c_char,
) -> *mut c_char {
    run_envelope(|| {
        let home = read_c_str(home)?;
        let path = SessionAnalyticsCache::default_path(&home);
        Ok(json!(path.to_string_lossy()))
    })
}

/// # Safety
/// `cache_id` must be a valid NUL-terminated UTF-8 C string.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn claudock_analytics_cache_release_json(
    cache_id: *const c_char,
) -> *mut c_char {
    run_envelope(|| {
        let id = read_c_str(cache_id)?;
        analytics_caches()
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&id);
        Ok(json!(true))
    })
}

#[derive(Debug, Deserialize)]
struct ScanAnalyticsRequest {
    home: String,
    profiles: Vec<Profile>,
    #[serde(rename = "sinceUnixMs")]
    since_unix_ms: i64,
    #[serde(default, rename = "nowUnixMs")]
    now_unix_ms: Option<i64>,
    #[serde(default, rename = "cacheId")]
    cache_id: Option<String>,
    #[serde(default, rename = "cachePath")]
    cache_path: Option<String>,
    #[serde(default, rename = "useCache")]
    use_cache: Option<bool>,
    #[serde(default, rename = "writeIntervalSecs")]
    write_interval_secs: Option<u64>,
    #[serde(default, rename = "tzOffsetSecs")]
    tz_offset_secs: Option<i32>,
}

/// # Safety
/// `request_json` must be a valid NUL-terminated UTF-8 C string.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn claudock_scan_analytics_json(request_json: *const c_char) -> *mut c_char {
    run_envelope(|| {
        let req: ScanAnalyticsRequest =
            serde_json::from_str(&read_c_str(request_json)?).map_err(json_err)?;
        let since = DateTime::from_timestamp_millis(req.since_unix_ms).ok_or_else(|| {
            (
                "invalid_argument".to_owned(),
                "invalid sinceUnixMs".to_owned(),
            )
        })?;
        let now = match req.now_unix_ms {
            Some(ms) => DateTime::from_timestamp_millis(ms).ok_or_else(|| {
                (
                    "invalid_argument".to_owned(),
                    "invalid nowUnixMs".to_owned(),
                )
            })?,
            None => Utc::now(),
        };
        let tz = match req.tz_offset_secs {
            Some(secs) => {
                let offset = FixedOffset::east_opt(secs).ok_or_else(|| {
                    (
                        "invalid_argument".to_owned(),
                        "invalid tzOffsetSecs".to_owned(),
                    )
                })?;
                CalendarTimeZone::Fixed(offset)
            }
            None => CalendarTimeZone::Local,
        };
        let use_cache = req
            .use_cache
            .unwrap_or(req.cache_id.is_some() || req.cache_path.is_some());
        let write_interval = Duration::from_secs(req.write_interval_secs.unwrap_or(0));

        let cache: Option<Arc<SessionAnalyticsCache>> = if use_cache {
            let resolved_path = match req.cache_path {
                Some(path) => Some(PathBuf::from(path)),
                None if req.cache_id.is_some() => None,
                None => Some(SessionAnalyticsCache::default_path(&req.home)),
            };
            if let Some(ref cid) = req.cache_id {
                let mut map = analytics_caches().lock().unwrap_or_else(|e| e.into_inner());
                if let Some(existing) = map.get(cid) {
                    Some(Arc::clone(existing))
                } else {
                    if map.len() >= 64
                        && let Some(evict) = map.keys().next().cloned()
                    {
                        map.remove(&evict);
                    }
                    let created =
                        Arc::new(SessionAnalyticsCache::new(resolved_path, write_interval));
                    map.insert(cid.clone(), Arc::clone(&created));
                    Some(created)
                }
            } else {
                Some(Arc::new(SessionAnalyticsCache::new(
                    resolved_path,
                    write_interval,
                )))
            }
        } else {
            None
        };

        let snapshot = SessionAnalytics::scan_with_options(
            &req.profiles,
            since,
            now,
            Utc::now(),
            tz,
            cache.as_deref(),
        );
        let last_read_bytes = cache
            .as_deref()
            .map(SessionAnalyticsCache::last_read_bytes)
            .unwrap_or(snapshot.scanned_bytes);
        Ok(json!({
            "snapshot": snapshot,
            "lastReadBytes": last_read_bytes,
        }))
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

#[derive(Debug, Deserialize)]
struct SyncSharedProfilesRequest {
    home: String,
    #[serde(default, rename = "dryRun", alias = "dry_run")]
    dry_run: bool,
    #[serde(
        default = "default_true",
        rename = "syncMcpOAuth",
        alias = "sync_mcp_oauth"
    )]
    sync_mcp_oauth: bool,
}

/// # Safety
/// `request_json` must be a valid NUL-terminated UTF-8 C string.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn claudock_sync_shared_profiles_json(
    request_json: *const c_char,
) -> *mut c_char {
    run_envelope(|| {
        let req: SyncSharedProfilesRequest =
            serde_json::from_str(&read_c_str(request_json)?).map_err(json_err)?;
        let options = SharedWorkspaceSyncOptions {
            dry_run: req.dry_run,
            sync_mcp_oauth: req.sync_mcp_oauth,
            backup_dir: None,
        };
        let report = SharedProfileWorkspace::sync_all(&req.home, &options).map_err(monitor_err)?;
        serde_json::to_value(report).map_err(json_err)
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
pub unsafe extern "C" fn claudock_mint_token_flow_start_json(
    request_json: *const c_char,
) -> *mut c_char {
    run_envelope(|| {
        let req: ProfileRequest =
            serde_json::from_str(&read_c_str(request_json)?).map_err(json_err)?;
        let flow = MintTokenFlow::start(req.profile, &req.home).map_err(mint_token_err)?;
        let auth_url = flow.authorization_url();
        let flow_id = Uuid::new_v4().to_string();
        let mut table = mint_flows().lock().unwrap_or_else(|e| e.into_inner());
        if table.len() >= 32 {
            table.remove(0);
        }
        table.push((flow_id.clone(), flow));
        Ok(json!({
            "flowId": flow_id,
            "authorizationURL": auth_url,
        }))
    })
}

#[derive(Debug, Deserialize)]
struct MintTokenFlowFinishRequest {
    home: String,
    #[serde(rename = "flowId")]
    flow_id: String,
    #[serde(rename = "pastedCode")]
    pasted_code: String,
}

/// # Safety
/// `request_json` must be a valid NUL-terminated UTF-8 C string.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn claudock_mint_token_flow_finish_json(
    request_json: *const c_char,
) -> *mut c_char {
    run_envelope(|| {
        let req: MintTokenFlowFinishRequest =
            serde_json::from_str(&read_c_str(request_json)?).map_err(json_err)?;
        let flow = {
            let mut table = mint_flows().lock().unwrap_or_else(|e| e.into_inner());
            let pos = table
                .iter()
                .position(|(id, _)| id == &req.flow_id)
                .ok_or_else(|| mint_token_err(MintTokenError::InvalidCode))?;
            table.remove(pos).1
        };
        let token = flow
            .finish(&req.pasted_code, &req.home)
            .map_err(mint_token_err)?;
        Ok(json!({
            "expiresAt": token.expires_at.map(|dt| dt.to_rfc3339_opts(SecondsFormat::Millis, true)),
            "provenance": token.provenance,
            "identityVerified": token.identity_verified(),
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

    #[test]
    fn ffi_analytics_credential_details_read_account_and_mint_flow_start() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().to_str().unwrap();

        // Set up a synthetic profile with .claude.json and a JSONL session log.
        let add_req = CString::new(json!({"home": home, "name": "alpha"}).to_string()).unwrap();
        let added = unsafe { take_json(claudock_profile_add_json(add_req.as_ptr())) };
        let profile = added["ok"].clone();
        let cfg_dir = PathBuf::from(profile["configDirectory"].as_str().unwrap());
        let acct = Uuid::new_v4().to_string();
        let org = Uuid::new_v4().to_string();
        std::fs::write(
            cfg_dir.join(".claude.json"),
            json!({
                "oauthAccount": {
                    "emailAddress": "alpha@example.test",
                    "accountUuid": acct,
                    "organizationUuid": org,
                }
            })
            .to_string(),
        )
        .unwrap();

        // Credential details returns email without ever exposing tokens.
        let details_req = CString::new(
            json!({"home": home, "profile": profile, "includePlan": false}).to_string(),
        )
        .unwrap();
        let details = unsafe { take_json(claudock_credential_details_json(details_req.as_ptr())) };
        assert_eq!(details["ok"]["email"], "alpha@example.test");
        assert!(details["ok"].get("accessToken").is_none());

        // MintTokenFlow start returns flowId and PKCE authorizationURL.
        let flow_req = CString::new(json!({"home": home, "profile": profile}).to_string()).unwrap();
        let flow_res = unsafe { take_json(claudock_mint_token_flow_start_json(flow_req.as_ptr())) };
        assert!(flow_res["ok"]["flowId"].as_str().is_some());
        let auth_url = flow_res["ok"]["authorizationURL"].as_str().unwrap();
        assert!(auth_url.starts_with("https://claude.com/cai/oauth/authorize?"));
        assert!(auth_url.contains("scope=user%3Ainference"));
        assert!(auth_url.contains("code_challenge_method=S256"));

        // Invalid pasted code fails cleanly without touching Keychain.
        let finish_req = CString::new(
            json!({
                "home": home,
                "flowId": flow_res["ok"]["flowId"],
                "pastedCode": "invalid-without-hash",
            })
            .to_string(),
        )
        .unwrap();
        let finish_err =
            unsafe { take_json(claudock_mint_token_flow_finish_json(finish_req.as_ptr())) };
        assert_eq!(finish_err["err"]["code"], "invalid_code");

        // Analytics scan with incremental cache.
        let projects = cfg_dir.join("projects/-Users-tester-app");
        std::fs::create_dir_all(&projects).unwrap();
        let session_file = projects.join("11111111-1111-4111-8111-111111111111.jsonl");
        let now_ms = 1_788_868_800_000i64; // 2026-09-08T12:00:00Z
        let since_ms = now_ms - 7 * 86_400 * 1_000;
        let line = json!({
            "type": "assistant",
            "timestamp": "2026-09-08T11:00:00Z",
            "cwd": "/Users/tester/app",
            "message": {
                "id": "msg-1",
                "usage": {
                    "input_tokens": 100,
                    "output_tokens": 50,
                    "cache_read_input_tokens": 25,
                    "cache_creation_input_tokens": 10
                }
            }
        });
        std::fs::write(&session_file, format!("{line}\n")).unwrap();

        let cache_path = dir.path().join("analytics-cache.json");
        let cache_id = Uuid::new_v4().to_string();
        let scan_req = CString::new(
            json!({
                "home": home,
                "profiles": [profile],
                "sinceUnixMs": since_ms,
                "nowUnixMs": now_ms,
                "cacheId": cache_id,
                "cachePath": cache_path.to_str().unwrap(),
                "useCache": true,
                "writeIntervalSecs": 0,
                "tzOffsetSecs": 0,
            })
            .to_string(),
        )
        .unwrap();
        let scan1 = unsafe { take_json(claudock_scan_analytics_json(scan_req.as_ptr())) };
        assert_eq!(scan1["ok"]["snapshot"]["totals"]["input"], 100);
        assert_eq!(scan1["ok"]["snapshot"]["totals"]["output"], 50);
        assert_eq!(scan1["ok"]["snapshot"]["scannedFiles"], 1);
        assert_eq!(scan1["ok"]["snapshot"]["truncated"], false);
        assert!(cache_path.exists());

        let scan2 = unsafe { take_json(claudock_scan_analytics_json(scan_req.as_ptr())) };
        assert_eq!(scan2["ok"]["snapshot"], scan1["ok"]["snapshot"]);
        assert!(scan2["ok"]["lastReadBytes"].as_i64().unwrap() < 128);

        let cid_c = CString::new(cache_id).unwrap();
        let rel = unsafe { take_json(claudock_analytics_cache_release_json(cid_c.as_ptr())) };
        assert_eq!(rel["ok"], true);

        // Read account & usage fetcher lifecycle for a Console login profile.
        let con_req = CString::new(json!({"home": home, "name": "billing"}).to_string()).unwrap();
        let con = unsafe { take_json(claudock_profile_add_console_login_json(con_req.as_ptr())) };
        let set_bal = CString::new(
            json!({"home": home, "profile": con["ok"], "amount": "50.00"}).to_string(),
        )
        .unwrap();
        let _ = unsafe { take_json(claudock_credit_set_balance_json(set_bal.as_ptr())) };

        let start_f = CString::new(json!({"home": home, "lockWaitSecs": 2}).to_string()).unwrap();
        let f_res = unsafe { take_json(claudock_usage_fetcher_start_json(start_f.as_ptr())) };
        let fid = f_res["ok"]["fetcherId"].as_str().unwrap().to_owned();

        let read_req = CString::new(
            json!({
                "home": home,
                "profile": con["ok"],
                "fetcherId": fid,
                "renew": true,
                "maxAgeSecs": 0,
            })
            .to_string(),
        )
        .unwrap();
        let read_res = unsafe { take_json(claudock_read_account_json(read_req.as_ptr())) };
        assert_eq!(read_res["ok"]["credit"]["balanceText"], "$50.00");

        let fid_c = CString::new(fid).unwrap();
        let fin = unsafe { take_json(claudock_usage_fetcher_finish_json(fid_c.as_ptr())) };
        assert_eq!(fin["ok"], true);
    }

    #[test]
    fn ffi_sync_shared_profiles_roundtrip() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().to_str().unwrap();

        let add_a = CString::new(json!({"home": home, "name": "alpha"}).to_string()).unwrap();
        let prof_a = unsafe { take_json(claudock_profile_add_json(add_a.as_ptr())) };
        let add_b = CString::new(json!({"home": home, "name": "beta"}).to_string()).unwrap();
        let prof_b = unsafe { take_json(claudock_profile_add_json(add_b.as_ptr())) };

        let dir_a = PathBuf::from(prof_a["ok"]["configDirectory"].as_str().unwrap());
        let dir_b = PathBuf::from(prof_b["ok"]["configDirectory"].as_str().unwrap());
        std::fs::write(
            dir_a.join(".claude.json"),
            json!({
                "oauthAccount": {"emailAddress": "a@fixture.test"},
                "theme": "dark",
                "mcpServers": {"srv": {"command": "npx"}}
            })
            .to_string(),
        )
        .unwrap();
        std::fs::write(
            dir_b.join(".claude.json"),
            json!({"oauthAccount": {"emailAddress": "b@fixture.test"}}).to_string(),
        )
        .unwrap();

        let dry_req =
            CString::new(json!({"home": home, "dryRun": true, "syncMcpOAuth": false}).to_string())
                .unwrap();
        let dry_res = unsafe { take_json(claudock_sync_shared_profiles_json(dry_req.as_ptr())) };
        assert_eq!(dry_res["ok"]["dryRun"], true);
        assert_eq!(dry_res["ok"]["profilesScanned"], 3);
        assert!(dry_res["ok"]["claudeJsonUpdated"].as_u64().unwrap() >= 2);

        let live_req =
            CString::new(json!({"home": home, "dryRun": false, "syncMcpOAuth": false}).to_string())
                .unwrap();
        let live_res = unsafe { take_json(claudock_sync_shared_profiles_json(live_req.as_ptr())) };
        assert_eq!(live_res["ok"]["dryRun"], false);
        assert_eq!(live_res["ok"]["profilesScanned"], 3);
        assert!(live_res["ok"]["claudeJsonUpdated"].as_u64().unwrap() >= 2);

        let b_after: Value =
            serde_json::from_slice(&std::fs::read(dir_b.join(".claude.json")).unwrap()).unwrap();
        assert_eq!(b_after["oauthAccount"]["emailAddress"], "b@fixture.test");
        assert_eq!(b_after["theme"], "dark");
        assert_eq!(b_after["mcpServers"]["srv"]["command"], "npx");
    }
}
