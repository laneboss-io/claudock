use crate::credentials::{CredentialStore, Credentials, SubscriptionPlan};
use crate::credit::APICreditStatus;
use crate::oauth::CredentialRefresher;
use crate::profile::{Profile, ProfileAuthKind, ProfileStore};
use crate::{MonitorError, VERSION};
use chrono::{DateTime, Duration, SecondsFormat, Utc};
use fs2::FileExt;
use regex::Regex;
use reqwest::blocking::Client;
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use serde_json::Value;
use std::cmp::Ordering;
use std::collections::{BTreeMap, HashSet};
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::thread;
use std::time::{Duration as StdDuration, Instant};
use uuid::Uuid;

fn serialize_date<S>(date: &DateTime<Utc>, serializer: S) -> Result<S::Ok, S::Error>
where
    S: Serializer,
{
    serializer.serialize_str(&date.to_rfc3339_opts(SecondsFormat::Millis, true))
}

fn serialize_option_date<S>(date: &Option<DateTime<Utc>>, serializer: S) -> Result<S::Ok, S::Error>
where
    S: Serializer,
{
    match date {
        Some(value) => {
            serializer.serialize_some(&value.to_rfc3339_opts(SecondsFormat::Millis, true))
        }
        None => serializer.serialize_none(),
    }
}

fn deserialize_date<'de, D>(deserializer: D) -> Result<DateTime<Utc>, D::Error>
where
    D: Deserializer<'de>,
{
    let value = String::deserialize(deserializer)?;
    DateTime::parse_from_rfc3339(&value)
        .map(|v| v.with_timezone(&Utc))
        .map_err(serde::de::Error::custom)
}

fn deserialize_optional_date<'de, D>(deserializer: D) -> Result<Option<DateTime<Utc>>, D::Error>
where
    D: Deserializer<'de>,
{
    Option::<String>::deserialize(deserializer)?
        .map(|value| {
            DateTime::parse_from_rfc3339(&value)
                .map(|v| v.with_timezone(&Utc))
                .map_err(serde::de::Error::custom)
        })
        .transpose()
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct UsageWindow {
    pub id: String,
    pub percent: f64,
    #[serde(
        default,
        rename = "resetsAt",
        skip_serializing_if = "Option::is_none",
        serialize_with = "serialize_option_date",
        deserialize_with = "deserialize_optional_date"
    )]
    pub resets_at: Option<DateTime<Utc>>,
    pub title: String,
}

impl UsageWindow {
    pub fn fraction(&self) -> f64 {
        (self.percent / 100.0).clamp(0.0, 1.0)
    }

    pub fn elapsed_fraction(&self, now: DateTime<Utc>) -> Option<f64> {
        let resets_at = self.resets_at?;
        let duration_secs = if self.id == "five_hour"
            || self.id.starts_with("session")
            || self.title.starts_with("5-hour")
        {
            5.0 * 3600.0
        } else if self.id.starts_with("seven_day")
            || self.id.starts_with("weekly")
            || self.title.starts_with("Weekly")
        {
            7.0 * 24.0 * 3600.0
        } else {
            return None;
        };
        let remaining_secs = (resets_at - now).num_milliseconds() as f64 / 1000.0;
        Some((1.0 - remaining_secs / duration_secs).clamp(0.0, 1.0))
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct UsageSnapshot {
    #[serde(default, rename = "extraUsageEnabled")]
    pub extra_usage_enabled: bool,
    #[serde(
        default,
        rename = "extraUsagePercent",
        skip_serializing_if = "Option::is_none"
    )]
    pub extra_usage_percent: Option<f64>,
    #[serde(
        rename = "fetchedAt",
        serialize_with = "serialize_date",
        deserialize_with = "deserialize_date"
    )]
    pub fetched_at: DateTime<Utc>,
    pub windows: Vec<UsageWindow>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct UsageDisplayWindows {
    pub session: Option<UsageWindow>,
    pub weekly: Option<UsageWindow>,
    pub fable: Option<UsageWindow>,
    pub others: Vec<UsageWindow>,
}

impl UsageSnapshot {
    pub fn peak(&self) -> Option<f64> {
        self.windows
            .iter()
            .map(|w| w.percent)
            .max_by(|a, b| a.partial_cmp(b).unwrap_or(Ordering::Equal))
    }

    pub fn parse(data: &[u8], now: DateTime<Utc>) -> Result<Self, MonitorError> {
        let root: Value =
            serde_json::from_slice(data).map_err(|_| MonitorError::InvalidResponse)?;
        let object = root.as_object().ok_or(MonitorError::InvalidResponse)?;
        let mut windows = Vec::new();

        if let Some(limits) = object.get("limits").and_then(Value::as_array) {
            for (index, entry) in limits.iter().enumerate() {
                let Some(entry) = entry.as_object() else {
                    continue;
                };
                let Some(percent) = valid_number(entry.get("percent")) else {
                    continue;
                };
                let kind = entry.get("kind").and_then(Value::as_str).unwrap_or("limit");
                let scope = entry.get("scope").and_then(Value::as_object);
                let label = scope
                    .and_then(|v| v.get("model"))
                    .and_then(Value::as_object)
                    .and_then(|v| v.get("display_name"))
                    .and_then(Value::as_str)
                    .or_else(|| {
                        scope
                            .and_then(|v| v.get("surface"))
                            .and_then(Value::as_object)
                            .and_then(|v| v.get("display_name"))
                            .and_then(Value::as_str)
                    });
                let title = match kind {
                    "session" => "5-hour session".to_owned(),
                    "weekly_all" => "Weekly · all models".to_owned(),
                    "weekly_scoped" => format!("Weekly · {}", label.unwrap_or("model limit")),
                    _ => label
                        .map(str::to_owned)
                        .unwrap_or_else(|| title_case(&kind.replace('_', " "))),
                };
                windows.push(UsageWindow {
                    id: format!("{kind}-{index}"),
                    title,
                    percent,
                    resets_at: parse_date(entry.get("resets_at")),
                });
            }
        }

        let legacy = [
            ("five_hour", "5-hour session", "session"),
            ("seven_day", "Weekly · all models", "weekly_all"),
            ("seven_day_opus", "Weekly · Opus", "weekly_scoped"),
            ("seven_day_sonnet", "Weekly · Sonnet", "weekly_scoped"),
            (
                "seven_day_oauth_apps",
                "Weekly · OAuth apps",
                "weekly_scoped",
            ),
            ("seven_day_cowork", "Weekly · Cowork", "weekly_scoped"),
        ];
        for (key, title, kind) in legacy {
            let duplicate = windows.iter().any(|w| {
                if kind == "weekly_scoped" {
                    w.title == title
                } else {
                    w.id.starts_with(&format!("{kind}-"))
                }
            });
            if duplicate {
                continue;
            }
            let Some(entry) = object.get(key).and_then(Value::as_object) else {
                continue;
            };
            let Some(percent) = valid_number(entry.get("utilization")) else {
                continue;
            };
            windows.push(UsageWindow {
                id: key.to_owned(),
                title: title.to_owned(),
                percent,
                resets_at: parse_date(entry.get("resets_at")),
            });
        }

        if windows.is_empty() {
            return Err(MonitorError::InvalidResponse);
        }

        let spend = object.get("spend").and_then(Value::as_object);
        let extra = object.get("extra_usage").and_then(Value::as_object);
        let enabled = spend
            .and_then(|m| m.get("enabled"))
            .and_then(Value::as_bool)
            .or_else(|| {
                extra
                    .and_then(|m| m.get("is_enabled"))
                    .and_then(Value::as_bool)
            })
            .unwrap_or(false);
        let extra_percent = spend
            .and_then(|m| valid_number(m.get("percent")))
            .or_else(|| extra.and_then(|m| valid_number(m.get("utilization"))));

        Ok(Self {
            windows,
            fetched_at: now,
            extra_usage_enabled: enabled,
            extra_usage_percent: extra_percent,
        })
    }

    pub fn display_windows(&self) -> UsageDisplayWindows {
        static FABLE_RE: OnceLock<Regex> = OnceLock::new();
        let regex = FABLE_RE.get_or_init(|| {
            Regex::new(r"(?i)\bFable(?:[ \t]*[0-9]+(?:\.[0-9]+)*)?\b").expect("valid regex")
        });

        let mut fable_indices: Vec<usize> = self
            .windows
            .iter()
            .enumerate()
            .filter_map(|(i, w)| regex.is_match(&w.title).then_some(i))
            .collect();
        fable_indices.sort_by(|a, b| window_priority(&self.windows[*a], &self.windows[*b]));
        let fable_idx = fable_indices.first().copied();

        let session_idx = self.windows.iter().enumerate().find_map(|(i, w)| {
            (Some(i) != fable_idx
                && (w.id == "five_hour"
                    || w.id.starts_with("session-")
                    || w.title == "5-hour session"))
                .then_some(i)
        });
        let weekly_idx = self.windows.iter().enumerate().find_map(|(i, w)| {
            (Some(i) != fable_idx
                && Some(i) != session_idx
                && (w.id == "seven_day"
                    || w.id.starts_with("weekly_all-")
                    || w.title == "Weekly · all models"))
                .then_some(i)
        });

        let selected: HashSet<usize> = [session_idx, weekly_idx, fable_idx]
            .into_iter()
            .flatten()
            .collect();
        let others = self
            .windows
            .iter()
            .enumerate()
            .filter(|(i, _)| !selected.contains(i))
            .map(|(_, w)| w.clone())
            .collect();

        UsageDisplayWindows {
            session: session_idx.map(|i| self.windows[i].clone()),
            weekly: weekly_idx.map(|i| self.windows[i].clone()),
            fable: fable_idx.map(|i| self.windows[i].clone()),
            others,
        }
    }

    pub fn governing_windows(&self) -> Vec<UsageWindow> {
        let display = self.display_windows();
        let main: Vec<_> = [display.session, display.weekly, display.fable]
            .into_iter()
            .flatten()
            .collect();
        if main.is_empty() {
            self.windows.clone()
        } else {
            main
        }
    }

    pub fn headroom(&self, now: DateTime<Utc>) -> Option<UsageHeadroom> {
        let effective: Vec<_> = self
            .governing_windows()
            .into_iter()
            .map(|window| {
                let used = if window.resets_at.is_some_and(|at| at <= now) {
                    0.0
                } else {
                    window.percent
                };
                (window, used)
            })
            .collect();
        // Match Swift `Sequence.max(by: { $0.1 < $1.1 })`: on ties, keep the FIRST element.
        let mut iter = effective.iter();
        let mut tightest = iter.next()?;
        for item in iter {
            if item.1 > tightest.1 {
                tightest = item;
            }
        }
        let (window, used) = tightest;
        let full: Vec<_> = effective.iter().filter(|(_, u)| *u >= 100.0).collect();
        let available_again = if full.is_empty() || full.iter().any(|(w, _)| w.resets_at.is_none())
        {
            None
        } else {
            full.iter().filter_map(|(w, _)| w.resets_at).max()
        };
        Some(UsageHeadroom {
            percent_left: (100.0 - *used).max(0.0),
            window: window.clone(),
            available_again,
        })
    }

    pub fn preferred_launch_window(&self) -> Option<UsageWindow> {
        let d = self.display_windows();
        d.fable
            .or(d.session)
            .or(d.weekly)
            .or_else(|| d.others.into_iter().next())
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct UsageHeadroom {
    pub percent_left: f64,
    pub window: UsageWindow,
    pub available_again: Option<DateTime<Utc>>,
}

impl UsageHeadroom {
    pub fn is_full(&self) -> bool {
        self.percent_left <= 0.0
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum AccountAvailability {
    Available,
    NearLimit,
    Full,
    Attention,
    Untracked,
}

impl AccountAvailability {
    pub const NEAR_LIMIT_PERCENT: f64 = 10.0;

    pub fn has_room(self) -> bool {
        matches!(self, Self::Available | Self::NearLimit)
    }

    pub fn needs_sign_in(error: &MonitorError) -> bool {
        matches!(
            error,
            MonitorError::LoginRequired
                | MonitorError::Unauthorized
                | MonitorError::NoCredentials
                | MonitorError::Expired
                | MonitorError::RefreshUncertain
                | MonitorError::PermissionDenied
        )
    }

    pub fn classify(
        profile: &Profile,
        snapshot: Option<&UsageSnapshot>,
        error: Option<&MonitorError>,
        now: DateTime<Utc>,
    ) -> Self {
        Self::classify_with_credit(profile, snapshot, error, None, false, now)
    }

    /// Exact match to `Sources/UsageCore/AccountAvailability.swift`: handles subscription
    /// headroom AND Console/Vertex credit status (`credit.left <= 0` -> Full, `credit.is_low()` -> NearLimit).
    pub fn classify_with_credit(
        profile: &Profile,
        snapshot: Option<&UsageSnapshot>,
        error: Option<&MonitorError>,
        credit: Option<&APICreditStatus>,
        credit_failed: bool,
        now: DateTime<Utc>,
    ) -> Self {
        Self::classify_with_options(profile, snapshot, error, credit, credit_failed, false, now)
    }

    /// Full availability classification including Console/Vertex credit and whether a subscription
    /// profile has a usable saved inference token (`MintTokenStatus::Active` or `Imported`).
    pub fn classify_with_options(
        profile: &Profile,
        snapshot: Option<&UsageSnapshot>,
        error: Option<&MonitorError>,
        credit: Option<&APICreditStatus>,
        credit_failed: bool,
        has_inference_token: bool,
        now: DateTime<Utc>,
    ) -> Self {
        if profile.is_vertex
            || profile.discovery_note.is_some()
            || profile.auth_kind == ProfileAuthKind::Endpoint
            || profile.auth_kind == ProfileAuthKind::Codex
        {
            return Self::Untracked;
        }
        if profile.auth_kind.tracks_credit() {
            if credit_failed {
                return Self::Attention;
            }
            let Some(credit) = credit else {
                return Self::Untracked;
            };
            if !credit.left().is_positive() {
                return Self::Full;
            }
            return if credit.is_low() {
                Self::NearLimit
            } else {
                Self::Available
            };
        }
        if error.is_some_and(Self::needs_sign_in) {
            return if profile.auth_kind == ProfileAuthKind::Subscription && has_inference_token {
                Self::Untracked
            } else {
                Self::Attention
            };
        }
        let Some(headroom) = snapshot.and_then(|s| s.headroom(now)) else {
            return if error.is_none() {
                Self::Untracked
            } else {
                Self::Attention
            };
        };
        if headroom.is_full() {
            Self::Full
        } else if headroom.percent_left < Self::NEAR_LIMIT_PERCENT {
            Self::NearLimit
        } else {
            Self::Available
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct UsageReading {
    #[serde(flatten)]
    pub snapshot: UsageSnapshot,
    pub plan: String,
}

impl UsageReading {
    pub fn from_snapshot(plan: SubscriptionPlan, snapshot: UsageSnapshot) -> Self {
        Self {
            plan: plan.raw_name().to_owned(),
            snapshot,
        }
    }

    pub fn plan(&self) -> SubscriptionPlan {
        SubscriptionPlan::from_raw(&self.plan)
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct UsageCacheEntry {
    #[serde(
        default,
        rename = "rateLimits",
        skip_serializing_if = "is_non_positive"
    )]
    pub rate_limits: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reading: Option<UsageReading>,
    #[serde(
        default,
        rename = "retryAt",
        skip_serializing_if = "Option::is_none",
        serialize_with = "serialize_option_date",
        deserialize_with = "deserialize_optional_date"
    )]
    pub retry_at: Option<DateTime<Utc>>,
}

fn is_non_positive(value: &i64) -> bool {
    *value <= 0
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct UsageCacheContents {
    pub profiles: BTreeMap<String, UsageCacheEntry>,
    pub version: u32,
}

impl Default for UsageCacheContents {
    fn default() -> Self {
        Self {
            version: 1,
            profiles: BTreeMap::new(),
        }
    }
}

pub struct UsageCache;

impl UsageCache {
    pub const MAXIMUM_BYTES: usize = 1_048_576;
    pub const MAXIMUM_PROFILES: usize = 256;
    pub const SPACING_MS: i64 = 500;
    pub const READING_LIFETIME_DAYS: i64 = 7;
    pub const COUNT_LIFETIME_SECS: i64 = 86_400;
    pub const LONGEST_COOLDOWN_SECS: i64 = 86_400;
    pub const CLOCK_SLACK_SECS: i64 = 60;

    pub fn file(home: impl AsRef<Path>) -> PathBuf {
        ProfileStore::directory(home).join("usage-cache.json")
    }

    pub fn lock_file(home: impl AsRef<Path>) -> PathBuf {
        ProfileStore::directory(home).join(".usage-cache-lock")
    }

    pub fn key(profile: &Profile) -> String {
        CredentialStore::service_name(profile)
    }

    /// Encodes `contents` in exact Swift `UsageCache.swift` format (sorted keys, unescaped slashes,
    /// `YYYY-MM-DDTHH:MM:SS.mmmZ` ISO 8601 UTC dates, <= 1 MiB, <= 256 profiles).
    pub fn encode(
        contents: &UsageCacheContents,
        now: DateTime<Utc>,
    ) -> Result<Vec<u8>, MonitorError> {
        let mut pruned = Self::pruned(contents.clone(), now);
        let data = serialize_sorted(&pruned)?;
        if data.len() <= Self::MAXIMUM_BYTES {
            return Ok(data);
        }
        // Keep the most recently used profiles that fit within the 1 MiB cap.
        let mut budget = Self::MAXIMUM_BYTES.saturating_sub(256);
        let mut sorted: Vec<_> = pruned.profiles.into_iter().collect();
        sorted.sort_by_key(|(_, entry)| std::cmp::Reverse(last_use(entry)));
        let mut kept = BTreeMap::new();
        for (key, entry) in sorted {
            let mut single = BTreeMap::new();
            single.insert(key.clone(), entry.clone());
            let size = serialize_sorted(&single)?.len();
            if size <= budget {
                budget -= size;
                kept.insert(key, entry);
            }
        }
        pruned.profiles = kept;
        let fitted = serialize_sorted(&pruned)?;
        if fitted.len() > Self::MAXIMUM_BYTES {
            return Err(MonitorError::Io(
                "usage cache exceeds its size limit".to_owned(),
            ));
        }
        Ok(fitted)
    }

    /// Decodes a `usage-cache.json` payload. Invalid per-profile entries (negative percentages,
    /// empty windows, negative rateLimits, non-service keys) are dropped without rejecting valid
    /// sibling entries, matching Swift `UsageCache.decode`.
    pub fn decode(data: &[u8]) -> Option<UsageCacheContents> {
        if data.len() > Self::MAXIMUM_BYTES {
            return None;
        }
        let root: Value = serde_json::from_slice(data).ok()?;
        let obj = root.as_object()?;
        if obj.get("version").and_then(Value::as_u64) != Some(1) {
            return None;
        }
        let raw_profiles = obj.get("profiles")?.as_object()?;
        let mut profiles = BTreeMap::new();
        for (key, val) in raw_profiles {
            if !valid_cache_key(key) {
                continue;
            }
            let Ok(entry) = serde_json::from_value::<UsageCacheEntry>(val.clone()) else {
                continue;
            };
            if valid_entry(&entry) {
                profiles.insert(key.clone(), entry);
            }
        }
        Some(UsageCacheContents {
            version: 1,
            profiles,
        })
    }

    pub fn pruned(mut contents: UsageCacheContents, now: DateTime<Utc>) -> UsageCacheContents {
        contents.version = 1;
        let reading_limit = Duration::days(Self::READING_LIFETIME_DAYS);
        let count_limit = Duration::seconds(Self::COUNT_LIFETIME_SECS);

        contents.profiles.retain(|_, entry| {
            if entry
                .reading
                .as_ref()
                .is_some_and(|r| now - r.snapshot.fetched_at > reading_limit)
            {
                entry.reading = None;
            }
            if entry.retry_at.is_none_or(|at| (now - at) >= count_limit) {
                entry.retry_at = None;
                entry.rate_limits = 0;
            }
            entry.reading.is_some() || entry.retry_at.is_some()
        });

        if contents.profiles.len() > Self::MAXIMUM_PROFILES {
            let mut entries: Vec<_> = contents.profiles.into_iter().collect();
            entries.sort_by_key(|(_, entry)| std::cmp::Reverse(last_use(entry)));
            contents.profiles = entries.into_iter().take(Self::MAXIMUM_PROFILES).collect();
        }
        contents
    }

    pub fn read(home: impl AsRef<Path>) -> UsageCacheContents {
        let path = Self::file(home);
        let Ok(file) = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC)
            .open(&path)
        else {
            return UsageCacheContents::default();
        };
        let Ok(meta) = file.metadata() else {
            return UsageCacheContents::default();
        };
        if !meta.is_file()
            || meta.uid() != unsafe { libc::geteuid() }
            || meta.len() > Self::MAXIMUM_BYTES as u64
        {
            return UsageCacheContents::default();
        }
        let mut data = Vec::with_capacity((meta.len() as usize).min(65_536));
        if file
            .take(Self::MAXIMUM_BYTES as u64 + 1)
            .read_to_end(&mut data)
            .is_err()
        {
            return UsageCacheContents::default();
        }
        Self::decode(&data).unwrap_or_default()
    }

    pub fn write(
        home: impl AsRef<Path>,
        contents: &UsageCacheContents,
        now: DateTime<Utc>,
    ) -> Result<(), MonitorError> {
        let home = home.as_ref();
        let dir = ProfileStore::directory(home);
        ensure_cache_dir(&dir)?;
        let data = Self::encode(contents, now)?;

        let tmp = dir.join(format!(".usage-cache-{}.tmp", Uuid::new_v4()));
        let mut file = OpenOptions::new()
            .create_new(true)
            .write(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
            .open(&tmp)?;

        let write_result = (|| -> std::io::Result<()> {
            file.write_all(&data)?;
            file.set_permissions(fs::Permissions::from_mode(0o600))?;
            file.sync_all()?;
            Ok(())
        })();
        drop(file);
        if let Err(err) = write_result {
            let _ = fs::remove_file(&tmp);
            return Err(err.into());
        }
        if let Err(err) = fs::rename(&tmp, Self::file(home)) {
            let _ = fs::remove_file(&tmp);
            return Err(err.into());
        }
        if let Ok(directory) = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_DIRECTORY | libc::O_CLOEXEC)
            .open(&dir)
        {
            let _ = directory.sync_all();
        }
        Ok(())
    }

    pub fn is_current(reading: &UsageReading, since: DateTime<Utc>, now: DateTime<Utc>) -> bool {
        reading.snapshot.fetched_at > since
            && reading.snapshot.fetched_at <= now + Duration::seconds(Self::CLOCK_SLACK_SECS)
    }

    pub fn cooldown(entry: &UsageCacheEntry, now: DateTime<Utc>) -> Option<DateTime<Utc>> {
        entry.retry_at.filter(|at| {
            *at > now
                && *at
                    <= now + Duration::seconds(Self::LONGEST_COOLDOWN_SECS + Self::CLOCK_SLACK_SECS)
        })
    }

    /// 60s * 2^(n-1) capped at 1800s, plus up to +25% jitter, final result capped at 1800s.
    pub fn backoff(rate_limits: u32, random: f64) -> Duration {
        let exp = rate_limits.max(1).saturating_sub(1).min(16) as i32;
        let base = (60.0 * 2_f64.powi(exp)).min(1800.0);
        let secs = (base * (1.0 + random.clamp(0.0, 1.0) / 4.0)).min(1800.0);
        Duration::milliseconds((secs * 1000.0).round() as i64)
    }

    pub fn random_unit() -> f64 {
        let bytes = *Uuid::new_v4().as_bytes();
        let bits = u64::from_le_bytes(bytes[..8].try_into().unwrap()) >> 11;
        (bits as f64) / ((1u64 << 53) as f64)
    }

    pub fn pause(
        last: Option<DateTime<Utc>>,
        now: DateTime<Utc>,
        spacing: StdDuration,
    ) -> Duration {
        let spacing_chrono =
            Duration::from_std(spacing).unwrap_or(Duration::milliseconds(Self::SPACING_MS));
        match last {
            Some(at) => (at + spacing_chrono - now)
                .max(Duration::zero())
                .min(spacing_chrono),
            None => Duration::zero(),
        }
    }

    pub fn last_request(lock: &mut File) -> Option<DateTime<Utc>> {
        let mut text = String::new();
        lock.seek(SeekFrom::Start(0)).ok()?;
        lock.read_to_string(&mut text).ok()?;
        let seconds = text.trim().parse::<f64>().ok()?;
        if !seconds.is_finite() || seconds <= 0.0 {
            return None;
        }
        DateTime::from_timestamp_millis((seconds * 1000.0).round() as i64)
    }

    pub fn record_request(lock: &mut File, at: DateTime<Utc>) {
        if lock.set_len(0).is_err() {
            return;
        }
        let _ = lock.seek(SeekFrom::Start(0));
        let _ = writeln!(lock, "{:.3}", at.timestamp_millis() as f64 / 1000.0);
        let _ = lock.sync_data();
    }

    pub fn open_lock(home: impl AsRef<Path>) -> Option<File> {
        let dir = ProfileStore::directory(home.as_ref());
        ensure_cache_dir(&dir).ok()?;
        let path = dir.join(".usage-cache-lock");
        let file = OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC)
            .open(path)
            .ok()?;
        let meta = file.metadata().ok()?;
        if !meta.is_file() || meta.nlink() != 1 || meta.uid() != unsafe { libc::geteuid() } {
            return None;
        }
        Some(file)
    }

    pub fn entries_for(
        profiles: &[Profile],
        home: impl AsRef<Path>,
        now: DateTime<Utc>,
    ) -> BTreeMap<String, UsageCacheEntry> {
        let source = Self::read(home);
        let mut out = BTreeMap::new();
        for profile in profiles.iter().filter(|p| p.supports_subscription_usage()) {
            let Some(mut entry) = source.profiles.get(&Self::key(profile)).cloned() else {
                continue;
            };
            if entry.reading.as_ref().is_some_and(|r| {
                r.snapshot.fetched_at > now + Duration::seconds(Self::CLOCK_SLACK_SECS)
            }) {
                entry.reading = None;
            }
            entry.retry_at = Self::cooldown(&entry, now);
            if entry.reading.is_some() || entry.retry_at.is_some() {
                out.insert(profile.id(), entry);
            }
        }
        out
    }
}

fn ensure_cache_dir(dir: &Path) -> Result<(), MonitorError> {
    match fs::symlink_metadata(dir) {
        Ok(meta) => {
            if !meta.file_type().is_dir() || meta.uid() != unsafe { libc::geteuid() } {
                return Err(MonitorError::Io("cache directory is unsafe".to_owned()));
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            if let Some(parent) = dir.parent() {
                fs::create_dir_all(parent)?;
            }
            if let Err(err) = fs::create_dir(dir)
                && err.kind() != std::io::ErrorKind::AlreadyExists
            {
                return Err(err.into());
            }
            let meta = fs::symlink_metadata(dir)?;
            if !meta.file_type().is_dir() || meta.uid() != unsafe { libc::geteuid() } {
                return Err(MonitorError::Io("cache directory is unsafe".to_owned()));
            }
            let _ = fs::set_permissions(dir, fs::Permissions::from_mode(0o700));
        }
        Err(e) => return Err(e.into()),
    }
    Ok(())
}

fn serialize_sorted<T: Serialize>(value: &T) -> Result<Vec<u8>, MonitorError> {
    // Converting through serde_json::Value ensures every object's keys are sorted alphabetically
    // (BTreeMap), matching Swift's JSONEncoder `[.sortedKeys, .withoutEscapingSlashes]`.
    let val = serde_json::to_value(value)?;
    Ok(serde_json::to_vec(&val)?)
}

fn last_use(entry: &UsageCacheEntry) -> DateTime<Utc> {
    entry
        .reading
        .as_ref()
        .map(|r| r.snapshot.fetched_at)
        .into_iter()
        .chain(entry.retry_at)
        .max()
        .unwrap_or(DateTime::<Utc>::MIN_UTC)
}

fn valid_cache_key(key: &str) -> bool {
    static KEY_RE: OnceLock<Regex> = OnceLock::new();
    let re = KEY_RE.get_or_init(|| {
        Regex::new(r"^Claude Code-credentials(?:-[0-9a-f]{8})?$").expect("valid regex")
    });
    re.is_match(key)
}

fn valid_entry(entry: &UsageCacheEntry) -> bool {
    entry.rate_limits >= 0
        && entry.rate_limits <= 100_000
        && entry.reading.as_ref().is_none_or(|r| {
            !r.snapshot.windows.is_empty()
                && r.snapshot
                    .windows
                    .iter()
                    .all(|w| w.percent.is_finite() && w.percent >= 0.0)
                && r.snapshot
                    .extra_usage_percent
                    .is_none_or(|v| v.is_finite() && v >= 0.0)
        })
}

#[derive(Debug, Clone, PartialEq)]
pub enum UsageResult {
    Current(UsageReading),
    Cached(UsageReading, MonitorError),
    Failed(MonitorError),
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct UsageRow {
    pub snapshot: Option<UsageSnapshot>,
    pub plan: Option<SubscriptionPlan>,
    pub error: Option<MonitorError>,
    pub retry_at: Option<DateTime<Utc>>,
}

impl UsageRow {
    pub fn merge(&mut self, entry: &UsageCacheEntry) {
        if let Some(reading) = &entry.reading
            && self
                .snapshot
                .as_ref()
                .is_none_or(|s| reading.snapshot.fetched_at > s.fetched_at)
        {
            self.snapshot = Some(reading.snapshot.clone());
            self.plan = Some(reading.plan());
            self.error = None;
        }
        if let Some(retry) = entry.retry_at
            && self.retry_at.is_none_or(|old| retry > old)
        {
            self.retry_at = Some(retry);
            self.error = Some(MonitorError::RateLimited(Some(retry)));
        }
    }

    pub fn is_cooling_down(&self, now: DateTime<Utc>) -> bool {
        self.retry_at.is_some_and(|at| at > now)
    }

    pub fn apply(&mut self, result: UsageResult) {
        match result {
            UsageResult::Current(reading) => {
                let plan = reading.plan();
                self.snapshot = Some(reading.snapshot);
                self.plan = Some(plan);
                self.error = None;
            }
            UsageResult::Cached(reading, reason) => {
                if self
                    .snapshot
                    .as_ref()
                    .is_none_or(|s| reading.snapshot.fetched_at > s.fetched_at)
                {
                    let plan = reading.plan();
                    self.snapshot = Some(reading.snapshot);
                    self.plan = Some(plan);
                }
                self.error = Some(reason);
            }
            UsageResult::Failed(reason) => {
                self.error = Some(reason);
            }
        }
        self.retry_at = match &self.error {
            Some(MonitorError::RateLimited(at)) => *at,
            _ => None,
        };
    }
}

pub struct UsageClient;

impl UsageClient {
    pub fn endpoint() -> Result<String, MonitorError> {
        #[cfg(feature = "test-endpoints")]
        {
            restricted_endpoint("CLAUDOCK_TEST_USAGE_ENDPOINT", "http://127.0.0.1:9/usage")
        }
        #[cfg(not(feature = "test-endpoints"))]
        {
            Ok("https://api.anthropic.com/api/oauth/usage".to_owned())
        }
    }

    pub fn fetch(credentials: &Credentials) -> Result<UsageSnapshot, MonitorError> {
        if credentials.expired(Utc::now()) {
            return Err(MonitorError::Expired);
        }
        let endpoint = Self::endpoint()?;
        let builder = Client::builder()
            .timeout(StdDuration::from_secs(15))
            .redirect(reqwest::redirect::Policy::none());
        #[cfg(feature = "test-endpoints")]
        let builder = builder.no_proxy();
        let client = builder.build().map_err(|_| MonitorError::Network)?;

        let response = client
            .get(endpoint)
            .header(
                "Authorization",
                format!("Bearer {}", credentials.access_token),
            )
            .header("anthropic-beta", "oauth-2025-04-20")
            .header("Accept", "application/json")
            .header("User-Agent", format!("Claudock/{VERSION}"))
            .send()
            .map_err(|_| MonitorError::Network)?;

        let now = Utc::now();
        let status = response.status().as_u16();
        let retry = response
            .headers()
            .get("Retry-After")
            .and_then(|v| v.to_str().ok())
            .and_then(|v| retry_date(v, now));
        let data = response.bytes().map_err(|_| MonitorError::Network)?;

        match status {
            200 => UsageSnapshot::parse(&data, now),
            401 => Err(MonitorError::Unauthorized),
            403 => Err(MonitorError::PermissionDenied),
            429 => Err(MonitorError::RateLimited(retry)),
            code => Err(MonitorError::Server(code)),
        }
    }

    /// Renews at most once for an expired token or HTTP 401, matching `UsageClient.swift`.
    pub fn fetch_renewing(
        profile: &Profile,
        home: impl AsRef<Path>,
    ) -> Result<(SubscriptionPlan, UsageSnapshot), MonitorError> {
        let home = home.as_ref();
        let creds = CredentialStore::read(profile, home)?;
        let refresher = CredentialRefresher::shared(home);
        Self::fetch_renewing_with(&creds, Self::fetch, |c| refresher.refresh(profile, c))
    }

    pub fn fetch_renewing_with<F, R>(
        credentials: &Credentials,
        mut request: F,
        renew: R,
    ) -> Result<(SubscriptionPlan, UsageSnapshot), MonitorError>
    where
        F: FnMut(&Credentials) -> Result<UsageSnapshot, MonitorError>,
        R: FnOnce(&Credentials) -> Result<Credentials, MonitorError>,
    {
        match request(credentials) {
            Ok(snapshot) => Ok((credentials.subscription_plan(), snapshot)),
            Err(err @ (MonitorError::Expired | MonitorError::Unauthorized)) => {
                let rejected = Utc::now();
                let renewed = match renew(credentials) {
                    Ok(creds) => creds,
                    Err(MonitorError::RateLimited(_)) => return Err(MonitorError::RefreshFailed),
                    Err(e) => return Err(e),
                };
                if err == MonitorError::Unauthorized {
                    let pause = UsageCache::pause(
                        Some(rejected),
                        Utc::now(),
                        StdDuration::from_millis(UsageCache::SPACING_MS as u64),
                    );
                    if let Ok(wait) = pause.to_std()
                        && !wait.is_zero()
                    {
                        thread::sleep(wait);
                    }
                }
                let snapshot = request(&renewed)?;
                Ok((renewed.subscription_plan(), snapshot))
            }
            Err(err) => Err(err),
        }
    }

    pub fn retry_date(header: Option<&str>, now: DateTime<Utc>) -> Option<DateTime<Utc>> {
        header.and_then(|h| retry_date(h, now))
    }
}

#[cfg(feature = "test-endpoints")]
fn restricted_endpoint(name: &str, fallback: &str) -> Result<String, MonitorError> {
    let value = std::env::var(name).unwrap_or_else(|_| fallback.to_owned());
    let url = reqwest::Url::parse(&value).map_err(|_| {
        MonitorError::Unsupported("test API base must use HTTP on literal 127.0.0.1.".to_owned())
    })?;
    if url.scheme() != "http" || url.host_str() != Some("127.0.0.1") {
        return Err(MonitorError::Unsupported(
            "test API base must use HTTP on literal 127.0.0.1.".to_owned(),
        ));
    }
    Ok(value)
}

fn retry_date(value: &str, now: DateTime<Utc>) -> Option<DateTime<Utc>> {
    let trimmed = value.trim();
    let seconds = trimmed
        .parse::<f64>()
        .ok()
        .filter(|v| v.is_finite())
        .or_else(|| {
            DateTime::parse_from_rfc2822(trimmed)
                .ok()
                .map(|at| (at.with_timezone(&Utc) - now).num_milliseconds() as f64 / 1000.0)
        })?;
    Some(now + Duration::milliseconds((seconds.clamp(300.0, 86_400.0) * 1000.0).round() as i64))
}

fn valid_number(value: Option<&Value>) -> Option<f64> {
    let number = value?.as_f64()?;
    (number.is_finite() && number >= 0.0 && number < i64::MAX as f64).then_some(number)
}

fn parse_date(value: Option<&Value>) -> Option<DateTime<Utc>> {
    value?
        .as_str()
        .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
        .map(|v| v.with_timezone(&Utc))
}

fn title_case(value: &str) -> String {
    value
        .split_whitespace()
        .map(|word| {
            let mut chars = word.chars();
            chars
                .next()
                .map(|c| c.to_uppercase().collect::<String>() + &chars.as_str().to_lowercase())
                .unwrap_or_default()
        })
        .collect::<Vec<_>>()
        .join(" ")
}

fn window_priority(a: &UsageWindow, b: &UsageWindow) -> Ordering {
    b.percent
        .partial_cmp(&a.percent)
        .unwrap_or(Ordering::Equal)
        .then_with(|| a.title.to_lowercase().cmp(&b.title.to_lowercase()))
        .then_with(|| {
            let ra = a.resets_at.unwrap_or(DateTime::<Utc>::MAX_UTC);
            let rb = b.resets_at.unwrap_or(DateTime::<Utc>::MAX_UTC);
            ra.cmp(&rb)
        })
        .then_with(|| a.id.cmp(&b.id))
}

// ---------------------------------------------------------------------------
// UsageFetcher (cross-process `.usage-cache-lock`, pacing, backoff)
// ---------------------------------------------------------------------------

enum FetchLock {
    Untried,
    Waiting(File, Instant),
    Held(File),
    Unavailable,
    Busy,
}

enum Turn {
    Request,
    Settled(UsageResult),
    Busy(Option<UsageCacheEntry>),
}

/// One pass of quota reads coordinated across processes via `.usage-cache-lock`.
pub struct UsageFetcher {
    home: PathBuf,
    lock_wait: StdDuration,
    spacing: StdDuration,
    started: DateTime<Utc>,
    lock: FetchLock,
    last_request: Option<DateTime<Utc>>,
}

impl UsageFetcher {
    pub fn new(home: impl AsRef<Path>, lock_wait: StdDuration) -> Self {
        Self {
            home: home.as_ref().to_path_buf(),
            lock_wait,
            spacing: StdDuration::from_millis(UsageCache::SPACING_MS as u64),
            started: Utc::now(),
            lock: FetchLock::Untried,
            last_request: None,
        }
    }

    pub fn reading<F>(&mut self, profile: &Profile, max_age: StdDuration, fetch: F) -> UsageResult
    where
        F: FnOnce(&Profile) -> Result<UsageReading, MonitorError>,
    {
        let key = UsageCache::key(profile);
        let max_age_chrono = Duration::from_std(max_age).unwrap_or(Duration::zero());
        let cutoff = self.started - max_age_chrono;

        if let Some(result) = settled(
            UsageCache::read(&self.home).profiles.get(&key),
            cutoff,
            Utc::now(),
        ) {
            return result;
        }

        match self.take_turn(&key, cutoff) {
            Turn::Settled(result) => return result,
            Turn::Busy(entry) => {
                return fallback(entry.and_then(|e| e.reading), MonitorError::UsageBusy);
            }
            Turn::Request => {}
        }

        // Another process may have saved this profile while we waited.
        let mut entry = UsageCache::read(&self.home)
            .profiles
            .get(&key)
            .cloned()
            .unwrap_or_default();
        if let Some(result) = settled(Some(&entry), cutoff, Utc::now()) {
            return result;
        }

        let mut previous = self.last_request;
        if let FetchLock::Held(ref mut file) = self.lock
            && let Some(recorded) = UsageCache::last_request(file)
        {
            previous = Some(previous.map_or(recorded, |p| p.max(recorded)));
        }
        let pause = UsageCache::pause(previous, Utc::now(), self.spacing);
        if let Ok(wait) = pause.to_std()
            && !wait.is_zero()
        {
            thread::sleep(wait);
        }

        let outcome = fetch(profile);
        let finished = Utc::now();
        self.last_request = Some(finished);
        if let FetchLock::Held(ref mut file) = self.lock {
            UsageCache::record_request(file, finished);
        }

        let result = match outcome {
            Ok(reading) => {
                entry = UsageCacheEntry {
                    reading: Some(reading.clone()),
                    retry_at: None,
                    rate_limits: 0,
                };
                UsageResult::Current(reading)
            }
            Err(MonitorError::RateLimited(retry_at)) => {
                let next_count = entry.rate_limits.clamp(0, 1_000) + 1;
                entry.rate_limits = next_count;
                let until = retry_at.unwrap_or_else(|| {
                    finished + UsageCache::backoff(next_count as u32, UsageCache::random_unit())
                });
                entry.retry_at = Some(until);
                fallback(
                    entry.reading.clone(),
                    MonitorError::RateLimited(Some(until)),
                )
            }
            Err(error) => fallback(entry.reading.clone(), error),
        };

        let mut saved = UsageCache::read(&self.home);
        saved.profiles.insert(key, entry);
        let _ = UsageCache::write(&self.home, &saved, finished);
        result
    }

    pub fn finish(&mut self) {
        let prev = std::mem::replace(&mut self.lock, FetchLock::Untried);
        if let FetchLock::Held(file) = prev {
            let _ = file.unlock();
        }
    }

    fn take_turn(&mut self, key: &str, cutoff: DateTime<Utc>) -> Turn {
        match &self.lock {
            FetchLock::Held(_) | FetchLock::Unavailable => return Turn::Request,
            FetchLock::Busy => {
                return Turn::Busy(UsageCache::read(&self.home).profiles.get(key).cloned());
            }
            FetchLock::Untried => {
                let Some(file) = UsageCache::open_lock(&self.home) else {
                    self.lock = FetchLock::Unavailable;
                    return Turn::Request;
                };
                self.lock = FetchLock::Waiting(file, Instant::now() + self.lock_wait);
            }
            FetchLock::Waiting(_, _) => {}
        }

        loop {
            let (try_res, deadline) = match &self.lock {
                FetchLock::Waiting(file, deadline) => (file.try_lock_exclusive(), *deadline),
                _ => return Turn::Request,
            };
            match try_res {
                Ok(()) => {
                    let prev = std::mem::replace(&mut self.lock, FetchLock::Unavailable);
                    if let FetchLock::Waiting(file, _) = prev {
                        self.lock = FetchLock::Held(file);
                    }
                    return Turn::Request;
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    let entry = UsageCache::read(&self.home).profiles.get(key).cloned();
                    if let Some(result) = settled(entry.as_ref(), cutoff, Utc::now()) {
                        return Turn::Settled(result);
                    }
                    if Instant::now() >= deadline {
                        self.lock = FetchLock::Busy;
                        return Turn::Busy(entry);
                    }
                    let jitter_ms = 50 + (UsageCache::random_unit() * 50.0) as u64;
                    thread::sleep(StdDuration::from_millis(jitter_ms));
                }
                Err(_) => {
                    self.lock = FetchLock::Unavailable;
                    return Turn::Request;
                }
            }
        }
    }
}

impl Drop for UsageFetcher {
    fn drop(&mut self) {
        self.finish();
    }
}

fn settled(
    entry: Option<&UsageCacheEntry>,
    cutoff: DateTime<Utc>,
    now: DateTime<Utc>,
) -> Option<UsageResult> {
    let entry = entry?;
    if let Some(reading) = &entry.reading
        && UsageCache::is_current(reading, cutoff, now)
    {
        return Some(UsageResult::Current(reading.clone()));
    }
    if let Some(until) = UsageCache::cooldown(entry, now) {
        return Some(fallback(
            entry.reading.clone(),
            MonitorError::RateLimited(Some(until)),
        ));
    }
    None
}

fn fallback(reading: Option<UsageReading>, error: MonitorError) -> UsageResult {
    match reading {
        Some(r) => UsageResult::Cached(r, error),
        None => UsageResult::Failed(error),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn instant() -> DateTime<Utc> {
        DateTime::from_timestamp(1_800_000_000, 0).unwrap()
    }

    fn make_reading(percent: f64, at: DateTime<Utc>, plan: SubscriptionPlan) -> UsageReading {
        UsageReading::from_snapshot(
            plan,
            UsageSnapshot {
                windows: vec![
                    UsageWindow {
                        id: "five_hour".to_owned(),
                        title: "5-hour session".to_owned(),
                        percent,
                        resets_at: Some(at + Duration::hours(1)),
                    },
                    UsageWindow {
                        id: "seven_day".to_owned(),
                        title: "Weekly · all models".to_owned(),
                        percent: percent / 2.0,
                        resets_at: None,
                    },
                ],
                fetched_at: at,
                extra_usage_enabled: false,
                extra_usage_percent: None,
            },
        )
    }

    #[test]
    fn backoff_and_jitter_match_swift_bounds() {
        assert_eq!(UsageCache::backoff(1, 0.0), Duration::seconds(60));
        assert_eq!(UsageCache::backoff(2, 0.0), Duration::seconds(120));
        assert_eq!(UsageCache::backoff(3, 0.0), Duration::seconds(240));
        assert_eq!(UsageCache::backoff(5, 0.0), Duration::seconds(960));
        assert_eq!(UsageCache::backoff(6, 0.0), Duration::seconds(1800));
        assert_eq!(UsageCache::backoff(0, 0.0), Duration::seconds(60));
        assert_eq!(UsageCache::backoff(1, 0.5), Duration::milliseconds(67_500));
        // Must never exceed 1800s even with max jitter.
        assert_eq!(UsageCache::backoff(6, 1.0), Duration::seconds(1800));
        assert_eq!(UsageCache::backoff(u32::MAX, 0.99), Duration::seconds(1800));
    }

    #[test]
    fn cache_json_matches_swift_dates_and_drops_bad_entries() {
        let now = instant();
        let alpha = "Claude Code-credentials-0a1b2c3d";
        let bravo = "Claude Code-credentials-4e5f6a7b";

        let mut contents = UsageCacheContents::default();
        contents.profiles.insert(
            alpha.to_owned(),
            UsageCacheEntry {
                reading: Some(make_reading(42.5, now, SubscriptionPlan::Max20x)),
                retry_at: Some(now + Duration::seconds(300)),
                rate_limits: 1,
            },
        );
        let encoded = UsageCache::encode(&contents, now).unwrap();
        let root: Value = serde_json::from_slice(&encoded).unwrap();
        assert_eq!(root["version"], 1);
        let entry = &root["profiles"][alpha];
        assert_eq!(entry["reading"]["plan"], "max20x");
        assert_eq!(entry["reading"]["fetchedAt"], "2027-01-15T08:00:00.000Z");
        assert_eq!(entry["retryAt"], "2027-01-15T08:05:00.000Z");
        assert_eq!(
            entry["reading"]["windows"][0]["resetsAt"],
            "2027-01-15T09:00:00.000Z"
        );
        // Optional None fields must be omitted, matching Swift's encodeIfPresent.
        assert!(entry["reading"]["windows"][1].get("resetsAt").is_none());
        assert!(entry["reading"].get("extraUsagePercent").is_none());

        // Round-trip.
        assert_eq!(UsageCache::decode(&encoded).unwrap(), contents);

        // Corrupt sibling entry is dropped while valid entry survives.
        let mut with_bad = contents.clone();
        with_bad.profiles.insert(
            bravo.to_owned(),
            UsageCacheEntry {
                reading: Some(make_reading(10.0, now, SubscriptionPlan::Pro)),
                retry_at: None,
                rate_limits: 0,
            },
        );
        let mut v = serde_json::to_value(&with_bad).unwrap();
        v["profiles"][alpha]["rateLimits"] = Value::from(-1);
        v["profiles"]["someone@example.com"] = v["profiles"][bravo].clone();
        let decoded = UsageCache::decode(&serde_json::to_vec(&v).unwrap()).unwrap();
        assert!(!decoded.profiles.contains_key(alpha));
        assert!(!decoded.profiles.contains_key("someone@example.com"));
        assert!(decoded.profiles.contains_key(bravo));
    }

    #[test]
    fn snapshot_parses_limits_and_legacy_and_classifies_fable() {
        let now = instant();
        let body = serde_json::json!({
            "limits": [
                {"kind": "session", "percent": 20.0, "resets_at": "2031-03-04T05:06:07Z"},
                {"kind": "weekly_scoped", "percent": 95.0, "scope": {"model": {"display_name": "Fable 5"}}},
                {"kind": "weekly_scoped", "percent": 40.0, "scope": {"model": {"display_name": "Fable 4.5"}}}
            ],
            "seven_day": {"utilization": 50.0, "resets_at": "2031-03-09T00:00:00Z"},
            "extra_usage": {"is_enabled": true, "utilization": 12.5}
        });
        let snap = UsageSnapshot::parse(&serde_json::to_vec(&body).unwrap(), now).unwrap();
        let display = snap.display_windows();
        assert_eq!(display.session.as_ref().unwrap().percent, 20.0);
        assert_eq!(display.weekly.as_ref().unwrap().percent, 50.0);
        assert_eq!(display.fable.as_ref().unwrap().title, "Weekly · Fable 5");
        assert_eq!(display.others.len(), 1);
        assert!(snap.extra_usage_enabled);
        assert_eq!(snap.extra_usage_percent, Some(12.5));

        let headroom = snap.headroom(now).unwrap();
        assert_eq!(headroom.percent_left, 5.0);
        assert_eq!(headroom.window.title, "Weekly · Fable 5");

        let profile = Profile::new("claude-work", "/tmp/work");
        assert_eq!(
            AccountAvailability::classify(&profile, Some(&snap), None, now),
            AccountAvailability::NearLimit
        );
    }

    #[test]
    fn pruning_and_size_limit_match_swift() {
        let now = instant();
        let mut contents = UsageCacheContents::default();
        for i in 0..300 {
            contents.profiles.insert(
                format!("Claude Code-credentials-{i:08x}"),
                UsageCacheEntry {
                    reading: Some(make_reading(
                        1.0,
                        now - Duration::seconds(i as i64),
                        SubscriptionPlan::Pro,
                    )),
                    retry_at: None,
                    rate_limits: 0,
                },
            );
        }
        let pruned = UsageCache::pruned(contents, now);
        assert_eq!(pruned.profiles.len(), 256);
        assert!(
            pruned
                .profiles
                .contains_key("Claude Code-credentials-00000000")
        );
        assert!(
            !pruned
                .profiles
                .contains_key("Claude Code-credentials-00000100")
        );
    }

    #[test]
    fn headroom_tie_keeps_first_governing_window_and_credit_availability_matches_swift() {
        use crate::credit::CreditDecimal;
        let now = instant();
        let snap = UsageSnapshot {
            windows: vec![
                UsageWindow {
                    id: "seven_day".to_owned(),
                    title: "Weekly · all models".to_owned(),
                    percent: 0.0,
                    resets_at: Some(now + Duration::days(3)),
                },
                UsageWindow {
                    id: "weekly_scoped-1".to_owned(),
                    title: "Weekly · Fable".to_owned(),
                    percent: 0.0,
                    resets_at: Some(now + Duration::days(3)),
                },
            ],
            fetched_at: now,
            extra_usage_enabled: false,
            extra_usage_percent: None,
        };
        assert_eq!(
            snap.headroom(now).unwrap().window.title,
            "Weekly · all models"
        );

        let mut console = Profile::new("claude-con", "/tmp/con");
        console.managed = true;
        console.auth_kind = ProfileAuthKind::ApiKey;
        assert_eq!(
            AccountAvailability::classify_with_credit(&console, None, None, None, false, now),
            AccountAvailability::Untracked
        );
        assert_eq!(
            AccountAvailability::classify_with_credit(&console, None, None, None, true, now),
            AccountAvailability::Attention
        );
        let full_credit = APICreditStatus::new(
            CreditDecimal::parse_exact("100").unwrap(),
            CreditDecimal::parse_exact("100").unwrap(),
            now,
        );
        assert_eq!(
            AccountAvailability::classify_with_credit(
                &console,
                None,
                None,
                Some(&full_credit),
                false,
                now
            ),
            AccountAvailability::Full
        );
        let low_credit = APICreditStatus::new(
            CreditDecimal::parse_exact("100").unwrap(),
            CreditDecimal::parse_exact("96").unwrap(),
            now,
        );
        assert_eq!(
            AccountAvailability::classify_with_credit(
                &console,
                None,
                None,
                Some(&low_credit),
                false,
                now
            ),
            AccountAvailability::NearLimit
        );
        let ok_credit = APICreditStatus::new(
            CreditDecimal::parse_exact("100").unwrap(),
            CreditDecimal::parse_exact("10").unwrap(),
            now,
        );
        assert_eq!(
            AccountAvailability::classify_with_credit(
                &console,
                None,
                None,
                Some(&ok_credit),
                false,
                now
            ),
            AccountAvailability::Available
        );
    }

    #[test]
    fn inference_token_classifies_needs_sign_in_subscription_as_untracked() {
        let now = instant();
        let sub = Profile::new("claude-synth", "/tmp/synth");
        let live_avail = make_reading(40.0, now, SubscriptionPlan::Max20x).snapshot;
        let live_near = make_reading(95.0, now, SubscriptionPlan::Max20x).snapshot;
        let live_full = make_reading(100.0, now, SubscriptionPlan::Max20x).snapshot;

        let sign_in_errors = [
            MonitorError::NoCredentials,
            MonitorError::LoginRequired,
            MonitorError::Expired,
            MonitorError::Unauthorized,
            MonitorError::RefreshUncertain,
            MonitorError::PermissionDenied,
        ];
        for err in &sign_in_errors {
            assert_eq!(
                AccountAvailability::classify_with_options(
                    &sub,
                    None,
                    Some(err),
                    None,
                    false,
                    true,
                    now
                ),
                AccountAvailability::Untracked,
                "sign-in error {err:?} with usable inference token should be Untracked"
            );
            assert_eq!(
                AccountAvailability::classify_with_options(
                    &sub,
                    Some(&live_avail),
                    Some(err),
                    None,
                    false,
                    true,
                    now
                ),
                AccountAvailability::Untracked,
                "cached sign-in error {err:?} with usable inference token should be Untracked"
            );
            assert_eq!(
                AccountAvailability::classify_with_options(
                    &sub,
                    None,
                    Some(err),
                    None,
                    false,
                    false,
                    now
                ),
                AccountAvailability::Attention,
                "sign-in error {err:?} without usable inference token must remain Attention"
            );
            assert_eq!(
                AccountAvailability::classify(&sub, None, Some(err), now),
                AccountAvailability::Attention,
                "legacy classify must default has_inference_token = false"
            );
        }

        // Healthy live readings stay governed by headroom even when an inference token is saved.
        assert_eq!(
            AccountAvailability::classify_with_options(
                &sub,
                Some(&live_avail),
                None,
                None,
                false,
                true,
                now
            ),
            AccountAvailability::Available
        );
        assert_eq!(
            AccountAvailability::classify_with_options(
                &sub,
                Some(&live_near),
                None,
                None,
                false,
                true,
                now
            ),
            AccountAvailability::NearLimit
        );
        assert_eq!(
            AccountAvailability::classify_with_options(
                &sub,
                Some(&live_full),
                None,
                None,
                false,
                true,
                now
            ),
            AccountAvailability::Full
        );

        // Non-sign-in errors without a snapshot still require attention even with a token.
        assert_eq!(
            AccountAvailability::classify_with_options(
                &sub,
                None,
                Some(&MonitorError::Network),
                None,
                false,
                true,
                now
            ),
            AccountAvailability::Attention
        );
    }
}
