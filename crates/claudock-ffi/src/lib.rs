use chrono::{DateTime, Duration as ChronoDuration, Utc};
use claudock_core::profile::service_name;
use claudock_core::{
    CredentialStore, MonitorError, ProfileStore, UsageCache, UsageCacheContents, UsageClient,
    UsageFetcher, UsageReading, UsageResult,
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

fn json_err(err: serde_json::Error) -> (String, String) {
    ("invalid_json".to_owned(), err.to_string())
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
}
