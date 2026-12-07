use crate::profile::{Profile, ProfileStore};
use crate::secrets::is_control_or_format;
use chrono::{
    DateTime, Datelike, Duration, FixedOffset, Local, NaiveDate, SecondsFormat, TimeZone, Timelike,
    Utc,
};
use regex::Regex;
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::os::unix::fs::{FileExt as UnixFileExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Component, Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration as StdDuration, Instant, SystemTime, UNIX_EPOCH};
use uuid::Uuid;

pub const SHARED_PROFILE_COMMAND: &str = "shared-history";

// Bounds apply to local metadata only. No credentials, API calls, or transcript contents leave this scanner.
pub const MAXIMUM_FILES: usize = 50_000;
pub const MAXIMUM_DIRECTORY_ENTRIES: usize = 400_000;
pub const MAXIMUM_LINE_BYTES: usize = 32 * 1_048_576;
pub const MAXIMUM_FILE_BYTES: u64 = 512 * 1_048_576;
pub const MAXIMUM_TOTAL_BYTES: u64 = 8 * 1_073_741_824;
pub const MAXIMUM_MESSAGES: usize = 250_000;
pub const MAXIMUM_SECONDS: u64 = 120;

const CACHE_VERSION: u32 = 1;
const MAXIMUM_STORED_CACHE_BYTES: usize = 256 * 1_048_576;
const CHUNK_SIZE: usize = 262_144;
const MAXIMUM_DAILY_BUCKETS: usize = 100_000;

fn serialize_date<S>(date: &DateTime<Utc>, serializer: S) -> Result<S::Ok, S::Error>
where
    S: Serializer,
{
    serializer.serialize_str(&date.to_rfc3339_opts(SecondsFormat::Millis, true))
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

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TokenTotals {
    pub input: i64,
    pub output: i64,
    #[serde(rename = "cacheRead")]
    pub cache_read: i64,
    #[serde(rename = "cacheWrite")]
    pub cache_write: i64,
}

impl TokenTotals {
    pub fn new(input: i64, output: i64, cache_read: i64, cache_write: i64) -> Self {
        Self {
            input,
            output,
            cache_read,
            cache_write,
        }
    }

    pub fn total(&self) -> i64 {
        Self::sum(
            Self::sum(self.input, self.output),
            Self::sum(self.cache_read, self.cache_write),
        )
    }

    pub fn sum(a: i64, b: i64) -> i64 {
        a.saturating_add(b)
    }

    pub fn add(&mut self, other: &Self) {
        self.input = Self::sum(self.input, other.input);
        self.output = Self::sum(self.output, other.output);
        self.cache_read = Self::sum(self.cache_read, other.cache_read);
        self.cache_write = Self::sum(self.cache_write, other.cache_write);
    }

    pub fn merge_maximum(&mut self, other: &Self) {
        self.input = self.input.max(other.input);
        self.output = self.output.max(other.output);
        self.cache_read = self.cache_read.max(other.cache_read);
        self.cache_write = self.cache_write.max(other.cache_write);
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionRecord {
    #[serde(rename = "sessionUUID")]
    pub session_uuid: String,
    #[serde(rename = "profileCommand")]
    pub profile_command: String,
    #[serde(rename = "filePath")]
    pub file_path: String,
    #[serde(rename = "projectPath", skip_serializing_if = "Option::is_none")]
    pub project_path: Option<String>,
    pub title: String,
    #[serde(
        rename = "modifiedAt",
        serialize_with = "serialize_date",
        deserialize_with = "deserialize_date"
    )]
    pub modified_at: DateTime<Utc>,
    pub tokens: TokenTotals,
    #[serde(rename = "hasUsage")]
    pub has_usage: bool,
}

impl SessionRecord {
    pub fn id(&self) -> String {
        format!("{}\0{}", self.profile_command, self.file_path)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DailyTokens {
    #[serde(
        serialize_with = "serialize_date",
        deserialize_with = "deserialize_date"
    )]
    pub day: DateTime<Utc>,
    pub tokens: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProfileTokens {
    pub command: String,
    pub tokens: TokenTotals,
    pub sessions: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AnalyticsSnapshot {
    pub sessions: Vec<SessionRecord>,
    pub daily: Vec<DailyTokens>,
    pub profiles: Vec<ProfileTokens>,
    pub totals: TokenTotals,
    pub truncated: bool,
    #[serde(rename = "scannedFiles")]
    pub scanned_files: usize,
    #[serde(rename = "eligibleFiles")]
    pub eligible_files: usize,
    #[serde(rename = "scannedBytes")]
    pub scanned_bytes: i64,
    #[serde(rename = "subagentTokens")]
    pub subagent_tokens: TokenTotals,
}

impl AnalyticsSnapshot {
    pub fn has_shared_history(&self) -> bool {
        self.profiles
            .iter()
            .any(|p| p.command == SHARED_PROFILE_COMMAND)
            || self
                .sessions
                .iter()
                .any(|s| s.profile_command == SHARED_PROFILE_COMMAND)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CalendarTimeZone {
    Local,
    Fixed(FixedOffset),
}

// ---------------------------------------------------------------------------
// SessionAnalyticsCache
// ---------------------------------------------------------------------------

const FLAG_INVALID_TIMESTAMP: u8 = 1;
const FLAG_INVALID_COUNTER: u8 = 2;
const FLAG_MISSING_COUNTER: u8 = 4;
const FLAG_FOUND_COUNTER: u8 = 8;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CachedRecord {
    pub flags: u8,
    pub time_secs: i64,
    pub time_nanos: u32,
    pub tokens: TokenTotals,
    pub identity: Option<String>,
}

impl CachedRecord {
    fn new() -> Self {
        Self {
            flags: 0,
            time_secs: 0,
            time_nanos: 0,
            tokens: TokenTotals::default(),
            identity: None,
        }
    }

    fn timestamp(&self) -> Option<DateTime<Utc>> {
        DateTime::from_timestamp(self.time_secs, self.time_nanos)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct CacheEntry {
    device: u64,
    inode: u64,
    size: u64,
    #[serde(rename = "mtimeSec")]
    mtime_sec: i64,
    #[serde(rename = "mtimeNsec")]
    mtime_nsec: i64,
    offset: u64,
    fingerprint: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    project: Option<String>,
    #[serde(rename = "parseFailure")]
    parse_failure: bool,
    #[serde(rename = "longLine")]
    long_line: bool,
    records: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct StoredCache {
    version: u32,
    entries: BTreeMap<String, CacheEntry>,
}

struct CacheState {
    entries: Option<HashMap<String, CacheEntry>>,
    last_write: Option<Instant>,
    last_read_bytes: i64,
}

/// Per-file incremental tail cache for session-log scans.
/// Stores token counters, timestamps, message identifiers, and reported working directories;
/// never message content. Corrupt or incompatible files are ignored and rebuilt.
pub struct SessionAnalyticsCache {
    path: Option<PathBuf>,
    write_interval: StdDuration,
    state: Mutex<CacheState>,
}

impl SessionAnalyticsCache {
    /// `path: None` keeps the cache in memory for this process only.
    pub fn new(path: Option<PathBuf>, write_interval: StdDuration) -> Self {
        Self {
            path,
            write_interval,
            state: Mutex::new(CacheState {
                entries: None,
                last_write: None,
                last_read_bytes: 0,
            }),
        }
    }

    /// `~/Library/Application Support/Claudock/session-analytics-cache.json` (macOS) or
    /// `$HOME/.config/claudock/session-analytics-cache.json` (Linux).
    pub fn default_path(home: impl AsRef<Path>) -> PathBuf {
        ProfileStore::directory(home).join("session-analytics-cache.json")
    }

    pub fn path(&self) -> Option<&Path> {
        self.path.as_deref()
    }

    pub fn write_interval(&self) -> StdDuration {
        self.write_interval
    }

    pub fn last_read_bytes(&self) -> i64 {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .last_read_bytes
    }

    fn take_entries(&self) -> HashMap<String, CacheEntry> {
        let guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(ref entries) = guard.entries {
            return entries.clone();
        }
        drop(guard);
        let Some(ref path) = self.path else {
            return HashMap::new();
        };
        let Ok(file) = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC)
            .open(path)
        else {
            return HashMap::new();
        };
        let Ok(meta) = file.metadata() else {
            return HashMap::new();
        };
        if !meta.is_file() || meta.len() > MAXIMUM_STORED_CACHE_BYTES as u64 {
            return HashMap::new();
        }
        let mut data = Vec::with_capacity((meta.len() as usize).min(1_048_576));
        if file
            .take(MAXIMUM_STORED_CACHE_BYTES as u64 + 1)
            .read_to_end(&mut data)
            .is_err()
        {
            return HashMap::new();
        }
        if data.len() > MAXIMUM_STORED_CACHE_BYTES {
            return HashMap::new();
        }
        let Ok(stored) = serde_json::from_slice::<StoredCache>(&data) else {
            return HashMap::new();
        };
        if stored.version != CACHE_VERSION {
            return HashMap::new();
        }
        stored.entries.into_iter().collect()
    }

    fn store(&self, updated: HashMap<String, CacheEntry>, changed: bool, read_bytes: i64) {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let loaded_from_disk = guard.entries.is_none();
        guard.entries = Some(updated.clone());
        guard.last_read_bytes = read_bytes;
        let Some(ref path) = self.path else {
            return;
        };
        let now_instant = Instant::now();
        let interval_elapsed = match guard.last_write {
            None => true,
            Some(prev) => now_instant.saturating_duration_since(prev) >= self.write_interval,
        };
        let due = changed && interval_elapsed;
        if !(due || (loaded_from_disk && !path.exists())) {
            return;
        }
        let ordered: BTreeMap<String, CacheEntry> = updated.into_iter().collect();
        let stored = StoredCache {
            version: CACHE_VERSION,
            entries: ordered,
        };
        let Ok(data) = serde_json::to_vec(&stored) else {
            return;
        };
        if data.len() > MAXIMUM_STORED_CACHE_BYTES {
            return;
        }
        let Some(dir) = path.parent() else {
            return;
        };
        if fs::create_dir_all(dir).is_err() {
            return;
        }
        let _ = fs::set_permissions(dir, fs::Permissions::from_mode(0o700));
        let Some(file_name) = path.file_name().and_then(|n| n.to_str()) else {
            return;
        };
        let temp = dir.join(format!(".{file_name}.{}", Uuid::new_v4()));
        let Ok(mut out) = OpenOptions::new()
            .create_new(true)
            .write(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
            .open(&temp)
        else {
            return;
        };
        let write_ok = out
            .write_all(&data)
            .and_then(|()| out.set_permissions(fs::Permissions::from_mode(0o600)));
        drop(out);
        if write_ok.is_err() {
            let _ = fs::remove_file(&temp);
            return;
        }
        if fs::rename(&temp, path).is_err() {
            let _ = fs::remove_file(&temp);
        } else {
            guard.last_write = Some(now_instant);
        }
    }

    pub fn pack(records: &[CachedRecord]) -> Vec<u8> {
        let mut data = Vec::with_capacity(records.len() * 64);
        for record in records {
            data.push(record.flags);
            data.extend_from_slice(&record.time_secs.to_le_bytes());
            data.extend_from_slice(&record.time_nanos.to_le_bytes());
            data.extend_from_slice(&record.tokens.input.to_le_bytes());
            data.extend_from_slice(&record.tokens.output.to_le_bytes());
            data.extend_from_slice(&record.tokens.cache_read.to_le_bytes());
            data.extend_from_slice(&record.tokens.cache_write.to_le_bytes());
            match &record.identity {
                None => data.extend_from_slice(&u16::MAX.to_le_bytes()),
                Some(id) => {
                    let bytes = id.as_bytes();
                    let len = u16::try_from(bytes.len()).unwrap_or(u16::MAX - 1);
                    data.extend_from_slice(&len.to_le_bytes());
                    data.extend_from_slice(&bytes[..len as usize]);
                }
            }
        }
        data
    }

    pub fn unpack(data: &[u8]) -> Option<Vec<CachedRecord>> {
        let mut records = Vec::new();
        let mut pos = 0usize;
        while pos < data.len() {
            if pos + 47 > data.len() {
                return None;
            }
            let flags = data[pos];
            pos += 1;
            let time_secs = i64::from_le_bytes(data[pos..pos + 8].try_into().ok()?);
            pos += 8;
            let time_nanos = u32::from_le_bytes(data[pos..pos + 4].try_into().ok()?);
            pos += 4;
            if time_nanos >= 1_000_000_000 {
                return None;
            }
            let input = i64::from_le_bytes(data[pos..pos + 8].try_into().ok()?);
            pos += 8;
            let output = i64::from_le_bytes(data[pos..pos + 8].try_into().ok()?);
            pos += 8;
            let cache_read = i64::from_le_bytes(data[pos..pos + 8].try_into().ok()?);
            pos += 8;
            let cache_write = i64::from_le_bytes(data[pos..pos + 8].try_into().ok()?);
            pos += 8;
            let len = u16::from_le_bytes(data[pos..pos + 2].try_into().ok()?);
            pos += 2;
            let identity = if len == u16::MAX {
                None
            } else {
                let n = len as usize;
                if pos + n > data.len() {
                    return None;
                }
                let text = std::str::from_utf8(&data[pos..pos + n]).ok()?.to_owned();
                pos += n;
                Some(text)
            };
            records.push(CachedRecord {
                flags,
                time_secs,
                time_nanos,
                tokens: TokenTotals::new(input, output, cache_read, cache_write),
                identity,
            });
        }
        Some(records)
    }
}

// ---------------------------------------------------------------------------
// SessionAnalytics scanner
// ---------------------------------------------------------------------------

struct ScannedFile {
    path: PathBuf,
    path_str: String,
    profile: String,
    root: String,
    modified: DateTime<Utc>,
    created: DateTime<Utc>,
    parent_session_path: Option<String>,
    project: Option<String>,
    has_usage: bool,
}

impl ScannedFile {
    fn is_subagent(&self) -> bool {
        self.parent_session_path.is_some()
    }

    fn session_id(&self) -> String {
        self.path
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or_default()
            .to_owned()
    }
}

struct Message {
    tokens: TokenTotals,
    date: DateTime<Utc>,
    owner: usize,
    is_subagent: bool,
}

struct RootCursor {
    root: String,
    command: String,
    directories: Vec<PathBuf>,
    next_directory: usize,
    current_entries: Option<std::vec::IntoIter<PathBuf>>,
    current_parent_session_path: Option<String>,
    subagent_directories: Vec<(PathBuf, String)>,
    exhausted: bool,
}

struct FileState {
    project: Option<String>,
    parse_failure: bool,
    long_line: bool,
    records: Vec<CachedRecord>,
}

impl FileState {
    fn new() -> Self {
        Self {
            project: None,
            parse_failure: false,
            long_line: false,
            records: Vec::new(),
        }
    }
}

pub struct SessionAnalytics;

impl SessionAnalytics {
    pub const SHARED_PROFILE_COMMAND: &'static str = SHARED_PROFILE_COMMAND;

    pub fn scan(
        profiles: &[Profile],
        since: DateTime<Utc>,
        now: DateTime<Utc>,
        cache: Option<&SessionAnalyticsCache>,
    ) -> AnalyticsSnapshot {
        Self::scan_with_options(
            profiles,
            since,
            now,
            Utc::now(),
            CalendarTimeZone::Local,
            cache,
        )
    }

    pub fn scan_with_options(
        profiles: &[Profile],
        since: DateTime<Utc>,
        now: DateTime<Utc>,
        wall_now: DateTime<Utc>,
        tz: CalendarTimeZone,
        cache: Option<&SessionAnalyticsCache>,
    ) -> AnalyticsSnapshot {
        let started = Instant::now();
        let mut truncated = false;
        let mut files: Vec<ScannedFile> = Vec::new();
        let mut seen_paths: HashSet<String> = HashSet::new();
        let mut entries: usize = 0;

        let timed_out = |started: Instant| -> bool {
            started.elapsed() >= StdDuration::from_secs(MAXIMUM_SECONDS)
        };

        let mut root_profiles: BTreeMap<PathBuf, HashSet<String>> = BTreeMap::new();
        for profile in profiles {
            if profile.config_directory.is_empty() {
                continue;
            }
            let selected = Path::new(&profile.config_directory).join("projects");
            let Ok(resolved) = fs::canonicalize(&selected) else {
                continue;
            };
            if !safe_directory(&resolved) {
                continue;
            }
            root_profiles
                .entry(resolved)
                .or_default()
                .insert(profile.command.clone());
        }

        let mut cursors: Vec<RootCursor> = root_profiles
            .into_iter()
            .map(|(root, commands)| {
                let command = if commands.len() > 1 {
                    SHARED_PROFILE_COMMAND.to_owned()
                } else {
                    commands.into_iter().next().unwrap_or_default()
                };
                let dirs = list_dir(&root, &mut entries, &mut truncated, started);
                RootCursor {
                    root: root.to_string_lossy().into_owned(),
                    command,
                    directories: dirs,
                    next_directory: 0,
                    current_entries: None,
                    current_parent_session_path: None,
                    subagent_directories: Vec::new(),
                    exhausted: false,
                }
            })
            .collect();

        // Collect one file per root per round so one large account does not exhaust the file cap.
        'collection: while cursors.iter().any(|c| !c.exhausted) {
            for cursor in &mut cursors {
                if cursor.exhausted {
                    continue;
                }
                if files.len() >= MAXIMUM_FILES
                    || entries > MAXIMUM_DIRECTORY_ENTRIES
                    || timed_out(started)
                {
                    truncated = true;
                    break 'collection;
                }
                if let Some(file) = next_file(
                    cursor,
                    &mut entries,
                    &mut truncated,
                    &mut seen_paths,
                    started,
                ) {
                    files.push(file);
                }
            }
        }

        // Group by root, prioritize recent sessions within each root, and interleave across roots.
        let mut grouped: BTreeMap<String, Vec<ScannedFile>> = BTreeMap::new();
        for file in files {
            grouped.entry(file.root.clone()).or_default().push(file);
        }
        for group in grouped.values_mut() {
            group.sort_by(|a, b| {
                b.modified
                    .cmp(&a.modified)
                    .then_with(|| a.path_str.cmp(&b.path_str))
            });
        }
        let max_len = grouped.values().map(Vec::len).max().unwrap_or(0);
        let mut groups: Vec<std::vec::IntoIter<ScannedFile>> =
            grouped.into_values().map(Vec::into_iter).collect();
        let mut ordered_files = Vec::with_capacity(seen_paths.len());
        for _ in 0..max_len {
            for group in &mut groups {
                if let Some(file) = group.next() {
                    ordered_files.push(file);
                }
            }
        }
        let mut files = ordered_files;

        let mut messages: HashMap<String, Message> = HashMap::new();
        let mut scanned_commands: BTreeSet<String> = BTreeSet::new();
        let mut scanned_files: usize = 0;
        let mut total_bytes: u64 = 0;
        let mut read_bytes: i64 = 0;
        let cached = cache
            .map(SessionAnalyticsCache::take_entries)
            .unwrap_or_default();
        let mut kept: HashMap<String, CacheEntry> = HashMap::new();
        let mut cache_changed = false;

        let mut chunk = vec![0u8; CHUNK_SIZE];
        let mut line: Vec<u8> = Vec::new();

        for index in 0..files.len() {
            if timed_out(started) || total_bytes >= MAXIMUM_TOTAL_BYTES {
                truncated = true;
                break;
            }
            let path_str = files[index].path_str.clone();
            let file = match OpenOptions::new()
                .read(true)
                .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC)
                .open(&files[index].path)
            {
                Ok(f) => f,
                Err(_) => {
                    truncated = true;
                    continue;
                }
            };
            let Ok(meta) = file.metadata() else {
                truncated = true;
                continue;
            };
            if !meta.is_file() || meta.len() > MAXIMUM_FILE_BYTES {
                truncated = true;
                continue;
            }

            let initial_size = meta.len();
            let dev = meta.dev();
            let ino = meta.ino();
            let mtime_sec = meta.mtime();
            let mtime_nsec = meta.mtime_nsec();

            let mut state = FileState::new();
            let mut file_bytes: u64 = 0;
            let mut resumed: Option<CacheEntry> = None;

            if let Some(entry) = cached.get(&path_str)
                && entry.device == dev
                && entry.inode == ino
                && entry.offset <= initial_size
                && !(entry.size == initial_size
                    && (entry.mtime_sec != mtime_sec || entry.mtime_nsec != mtime_nsec))
                && total_bytes.saturating_add(initial_size) <= MAXIMUM_TOTAL_BYTES
                && let Some(expected_fp) = base64_decode(&entry.fingerprint)
                && fingerprint_before(&file, entry.offset, &mut read_bytes) == expected_fp
                && let Some(packed_records) = base64_decode(&entry.records)
                && let Some(records) = SessionAnalyticsCache::unpack(&packed_records)
            {
                state = FileState {
                    project: entry.project.clone(),
                    parse_failure: entry.parse_failure,
                    long_line: entry.long_line,
                    records,
                };
                resumed = Some(entry.clone());
                file_bytes = entry.offset;
                total_bytes = total_bytes.saturating_add(file_bytes);
            }

            let mut complete_offset = file_bytes;
            line.clear();
            let mut skipping_long_line = false;
            let mut io_failed = false;

            let mut handle = file;
            if file_bytes > 0 && handle.seek(SeekFrom::Start(file_bytes)).is_err() {
                io_failed = true;
            }

            if !io_failed {
                while file_bytes < initial_size
                    && total_bytes < MAXIMUM_TOTAL_BYTES
                    && !timed_out(started)
                {
                    let remaining_file = (initial_size - file_bytes) as usize;
                    let remaining_total = (MAXIMUM_TOTAL_BYTES - total_bytes) as usize;
                    let capacity = CHUNK_SIZE.min(remaining_file).min(remaining_total);
                    if capacity == 0 {
                        break;
                    }
                    let n = match handle.read(&mut chunk[..capacity]) {
                        Ok(n) => n,
                        Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                        Err(_) => {
                            io_failed = true;
                            break;
                        }
                    };
                    scanned_commands.insert(files[index].profile.clone());
                    if n == 0 {
                        break;
                    }
                    let chunk_offset = file_bytes;
                    file_bytes += n as u64;
                    total_bytes += n as u64;
                    read_bytes = read_bytes.saturating_add(n as i64);

                    let buf = &chunk[..n];
                    let mut start = 0usize;
                    while start < buf.len() {
                        let newline = buf[start..].iter().position(|&b| b == b'\n');
                        let end = newline.map_or(buf.len(), |off| start + off);
                        if !skipping_long_line {
                            if line.len() + (end - start) <= MAXIMUM_LINE_BYTES {
                                line.extend_from_slice(&buf[start..end]);
                            } else {
                                truncated = true;
                                line.clear();
                                skipping_long_line = true;
                            }
                        }
                        if newline.is_some() {
                            if skipping_long_line {
                                state.long_line = true;
                            } else {
                                parse_line(&line, false, &mut state);
                            }
                            line.clear();
                            skipping_long_line = false;
                            start = end + 1;
                            complete_offset = chunk_offset + start as u64;
                        } else {
                            break;
                        }
                    }
                }
            }

            if io_failed || file_bytes < initial_size {
                truncated = true;
            } else {
                scanned_files += 1;
                scanned_commands.insert(files[index].profile.clone());
                if let Some(mut entry) = resumed
                    && entry.offset == complete_offset
                {
                    cache_changed = cache_changed
                        || entry.size != initial_size
                        || entry.mtime_sec != mtime_sec
                        || entry.mtime_nsec != mtime_nsec;
                    entry.size = initial_size;
                    entry.mtime_sec = mtime_sec;
                    entry.mtime_nsec = mtime_nsec;
                    kept.insert(path_str.clone(), entry);
                } else {
                    cache_changed = true;
                    let fp = fingerprint_before(&handle, complete_offset, &mut read_bytes);
                    let packed = SessionAnalyticsCache::pack(&state.records);
                    kept.insert(
                        path_str.clone(),
                        CacheEntry {
                            device: dev,
                            inode: ino,
                            size: initial_size,
                            mtime_sec,
                            mtime_nsec,
                            offset: complete_offset,
                            fingerprint: base64_encode(&fp),
                            project: state.project.clone(),
                            parse_failure: state.parse_failure,
                            long_line: state.long_line,
                            records: base64_encode(&packed),
                        },
                    );
                }
                // The unfinished tail is parsed on every scan and never cached.
                if !skipping_long_line && !line.is_empty() {
                    parse_line(&line, true, &mut state);
                }
            }

            if state.parse_failure || state.long_line {
                truncated = true;
            }
            files[index].project = state.project;

            for record in &state.records {
                replay_record(
                    record,
                    index,
                    since,
                    now,
                    wall_now,
                    &mut files,
                    &mut messages,
                    &mut truncated,
                );
            }
        }

        let mut by_file = vec![TokenTotals::default(); files.len()];
        let mut totals = TokenTotals::default();
        let mut subagent_tokens = TokenTotals::default();
        let mut by_profile: HashMap<String, TokenTotals> = HashMap::new();
        let parent_indices: HashMap<String, usize> = files
            .iter()
            .enumerate()
            .filter(|(_, f)| !f.is_subagent())
            .map(|(i, f)| (f.path_str.clone(), i))
            .collect();

        let mut daily: BTreeMap<DateTime<Utc>, i64> = BTreeMap::new();
        let today_date = local_naive_date(now, tz);
        let mut day_date = local_naive_date(since, tz);
        let mut bucket_count = 0usize;
        while day_date <= today_date {
            if bucket_count >= MAXIMUM_DAILY_BUCKETS {
                truncated = true;
                break;
            }
            let day_start = start_of_day_for_naive(day_date, tz);
            daily.insert(day_start, 0);
            bucket_count += 1;
            let Some(next) = day_date.succ_opt() else {
                truncated = true;
                break;
            };
            day_date = next;
        }

        for message in messages.values() {
            totals.add(&message.tokens);
            if message.is_subagent {
                subagent_tokens.add(&message.tokens);
            }
            let profile = &files[message.owner].profile;
            by_profile
                .entry(profile.clone())
                .or_default()
                .add(&message.tokens);
            let session_owner = files[message.owner]
                .parent_session_path
                .as_ref()
                .and_then(|p| parent_indices.get(p).copied())
                .unwrap_or(message.owner);
            by_file[session_owner].add(&message.tokens);
            files[session_owner].has_usage = true;

            let msg_day = start_of_day(message.date, tz);
            let entry = daily.entry(msg_day).or_insert(0);
            *entry = TokenTotals::sum(*entry, message.tokens.total());
        }

        let mut sessions = Vec::new();
        let mut session_counts: HashMap<String, usize> = HashMap::new();
        for (index, file) in files.iter().enumerate() {
            if file.is_subagent() || (file.modified < since && !file.has_usage) {
                continue;
            }
            let folder = file
                .project
                .as_deref()
                .and_then(|p| {
                    Path::new(p)
                        .file_name()
                        .and_then(|n| n.to_str())
                        .filter(|s| !s.is_empty())
                })
                .unwrap_or("Session");
            let prefix: String = folder.chars().take(80).collect();
            let title = format!("{prefix} · {}", format_title_date(file.modified, tz));
            *session_counts.entry(file.profile.clone()).or_insert(0) += 1;
            sessions.push(SessionRecord {
                session_uuid: file.session_id(),
                profile_command: file.profile.clone(),
                file_path: file.path_str.clone(),
                project_path: file.project.clone(),
                title,
                modified_at: file.modified,
                tokens: by_file[index],
                has_usage: file.has_usage,
            });
        }

        let profile_rows: Vec<ProfileTokens> = scanned_commands
            .into_iter()
            .map(|command| ProfileTokens {
                tokens: by_profile.get(&command).copied().unwrap_or_default(),
                sessions: session_counts.get(&command).copied().unwrap_or(0),
                command,
            })
            .collect();

        if let Some(cache) = cache {
            let changed = cache_changed || kept.len() != cached.len();
            cache.store(kept, changed, read_bytes);
        }

        AnalyticsSnapshot {
            sessions,
            daily: daily
                .into_iter()
                .map(|(day, tokens)| DailyTokens { day, tokens })
                .collect(),
            profiles: profile_rows,
            totals,
            truncated,
            scanned_files,
            eligible_files: files.len(),
            scanned_bytes: total_bytes.min(i64::MAX as u64) as i64,
            subagent_tokens,
        }
    }
}

fn list_dir(
    dir: &Path,
    entries: &mut usize,
    truncated: &mut bool,
    started: Instant,
) -> Vec<PathBuf> {
    let Ok(read_dir) = fs::read_dir(dir) else {
        *truncated = true;
        return Vec::new();
    };
    let mut result = Vec::new();
    for item in read_dir {
        let Ok(entry) = item else {
            *truncated = true;
            break;
        };
        let name = entry.file_name();
        if name.to_string_lossy().starts_with('.') {
            continue;
        }
        *entries += 1;
        if *entries > MAXIMUM_DIRECTORY_ENTRIES
            || started.elapsed() >= StdDuration::from_secs(MAXIMUM_SECONDS)
        {
            *truncated = true;
            break;
        }
        result.push(entry.path());
    }
    result.sort_by(|a, b| a.as_os_str().cmp(b.as_os_str()));
    result
}

fn is_workflow_dir_name(name: &str) -> bool {
    static WORKFLOW_RE: OnceLock<Regex> = OnceLock::new();
    let re = WORKFLOW_RE
        .get_or_init(|| Regex::new(r"^wf_[A-Za-z0-9_-]{1,128}$").expect("valid workflow regex"));
    re.is_match(name)
}

fn is_standard_uuid(name: &str) -> bool {
    let bytes = name.as_bytes();
    bytes.len() == 36
        && bytes[8] == b'-'
        && bytes[13] == b'-'
        && bytes[18] == b'-'
        && bytes[23] == b'-'
        && Uuid::parse_str(name).is_ok()
}

fn next_file(
    cursor: &mut RootCursor,
    entries: &mut usize,
    truncated: &mut bool,
    seen_paths: &mut HashSet<String>,
    started: Instant,
) -> Option<ScannedFile> {
    while started.elapsed() < StdDuration::from_secs(MAXIMUM_SECONDS)
        && *entries <= MAXIMUM_DIRECTORY_ENTRIES
    {
        if let Some(ref mut iter) = cursor.current_entries {
            let Some(file) = iter.next() else {
                cursor.current_entries = None;
                continue;
            };
            let Ok(meta) = fs::symlink_metadata(&file) else {
                continue;
            };
            let file_type = meta.file_type();
            if file_type.is_symlink() {
                continue;
            }
            let file_name = file.file_name().and_then(|s| s.to_str()).unwrap_or("");
            if let Some(ref parent_path) = cursor.current_parent_session_path
                && file_type.is_dir()
                && file_name == "workflows"
                && file
                    .parent()
                    .and_then(|p| p.file_name())
                    .and_then(|s| s.to_str())
                    == Some("subagents")
                && safe_directory(&file)
            {
                let parent_clone = parent_path.clone();
                let workflows = list_dir(&file, entries, truncated, started);
                for workflow in workflows {
                    let wf_name = workflow.file_name().and_then(|s| s.to_str()).unwrap_or("");
                    if is_workflow_dir_name(wf_name) && safe_directory(&workflow) {
                        cursor
                            .subagent_directories
                            .push((workflow, parent_clone.clone()));
                    }
                }
                continue;
            }
            if cursor.current_parent_session_path.is_none()
                && file_type.is_dir()
                && is_standard_uuid(file_name)
            {
                let subagents = file.join("subagents");
                if safe_directory(&subagents)
                    && let Some(parent_dir) = file.parent()
                {
                    let parent_path = parent_dir
                        .join(format!("{file_name}.jsonl"))
                        .to_string_lossy()
                        .into_owned();
                    cursor.subagent_directories.push((subagents, parent_path));
                }
                continue;
            }
            if file.extension().and_then(|s| s.to_str()) != Some("jsonl") || !file_type.is_file() {
                continue;
            }
            let Some(modified) = meta.modified().ok().and_then(system_time_to_utc) else {
                continue;
            };
            let path_str = file.to_string_lossy().into_owned();
            if !seen_paths.insert(path_str.clone()) {
                continue;
            }
            let created = meta
                .created()
                .ok()
                .and_then(system_time_to_utc)
                .unwrap_or(modified);
            return Some(ScannedFile {
                path: file,
                path_str,
                profile: cursor.command.clone(),
                root: cursor.root.clone(),
                modified,
                created,
                parent_session_path: cursor.current_parent_session_path.clone(),
                project: None,
                has_usage: false,
            });
        }

        let directory = if let Some((nested, parent_path)) = cursor.subagent_directories.pop() {
            cursor.current_parent_session_path = Some(parent_path);
            nested
        } else {
            if cursor.next_directory >= cursor.directories.len() {
                cursor.exhausted = true;
                return None;
            }
            let dir = cursor.directories[cursor.next_directory].clone();
            cursor.next_directory += 1;
            cursor.current_parent_session_path = None;
            dir
        };

        if !safe_directory(&directory) {
            continue;
        }
        let listed = list_dir(&directory, entries, truncated, started);
        cursor.current_entries = Some(listed.into_iter());
    }
    *truncated = true;
    None
}

fn fingerprint_before(file: &File, offset: u64, read_bytes: &mut i64) -> Vec<u8> {
    let count = offset.min(64) as usize;
    if count == 0 {
        return Vec::new();
    }
    let mut buf = vec![0u8; count];
    let start = offset - count as u64;
    let mut filled = 0usize;
    while filled < count {
        match file.read_at(&mut buf[filled..], start + filled as u64) {
            Ok(0) => break,
            Ok(n) => {
                filled += n;
                *read_bytes = read_bytes.saturating_add(n as i64);
            }
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => return Vec::new(),
        }
    }
    if filled == count { buf } else { Vec::new() }
}

fn contains_subslice(haystack: &[u8], needle: &[u8]) -> bool {
    if needle.is_empty() {
        return true;
    }
    haystack.windows(needle.len()).any(|w| w == needle)
}

fn parse_line(data: &[u8], is_tail: bool, state: &mut FileState) {
    if data.is_empty() {
        return;
    }
    // Fast prefilter for large progress/tool/content-only records.
    if state.project.is_some()
        && data.len() > 4_096
        && !contains_subslice(data, b"\"usage\"")
        && !contains_subslice(data, b"\\u")
    {
        return;
    }
    let Ok(Value::Object(object)) = serde_json::from_slice::<Value>(data) else {
        if !is_tail {
            state.parse_failure = true;
        }
        return;
    };
    if state.project.is_none()
        && let Some(cwd) = object.get("cwd").and_then(Value::as_str)
        && cwd.starts_with('/')
        && cwd.len() <= 4_096
        && !cwd.chars().any(is_control_or_format)
    {
        state.project = Some(cwd.to_owned());
    }
    if object.get("type").and_then(Value::as_str) != Some("assistant") {
        return;
    }
    let Some(message) = object.get("message").and_then(Value::as_object) else {
        return;
    };
    let Some(usage) = message.get("usage").and_then(Value::as_object) else {
        return;
    };

    let mut record = CachedRecord::new();
    let ts_result = object
        .get("timestamp")
        .and_then(Value::as_str)
        .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
        .map(|dt| dt.with_timezone(&Utc));
    let Some(timestamp) = ts_result else {
        record.flags |= FLAG_INVALID_TIMESTAMP;
        state.records.push(record);
        return;
    };
    record.time_secs = timestamp.timestamp();
    record.time_nanos = timestamp.timestamp_subsec_nanos();

    let mut counters = [0i64; 4];
    for (idx, name) in [
        "input_tokens",
        "output_tokens",
        "cache_read_input_tokens",
        "cache_creation_input_tokens",
    ]
    .iter()
    .enumerate()
    {
        let Some(value) = usage.get(*name) else {
            record.flags |= FLAG_MISSING_COUNTER;
            continue;
        };
        let Some(parsed) = parse_non_negative_i64(value) else {
            record.flags |= FLAG_INVALID_COUNTER;
            state.records.push(record);
            return;
        };
        record.flags |= FLAG_FOUND_COUNTER;
        counters[idx] = parsed;
    }
    record.tokens = TokenTotals::new(counters[0], counters[1], counters[2], counters[3]);

    if let Some(id) = nonempty_string(message.get("id")) {
        record.identity = Some(format!("message:{id}"));
    } else if let Some(id) = nonempty_string(object.get("requestId")) {
        record.identity = Some(format!("request:{id}"));
    } else if let Some(id) = nonempty_string(object.get("uuid")) {
        record.identity = Some(format!("record:{id}"));
    }

    state.records.push(record);
}

fn parse_non_negative_i64(value: &Value) -> Option<i64> {
    let Value::Number(n) = value else {
        return None;
    };
    if let Some(u) = n.as_u64() {
        return i64::try_from(u).ok();
    }
    if let Some(i) = n.as_i64() {
        return (i >= 0).then_some(i);
    }
    let f = n.as_f64()?;
    if !f.is_finite() || f < 0.0 || f.fract() != 0.0 || f >= 9_223_372_036_854_775_808.0 {
        return None;
    }
    Some(f as i64)
}

fn nonempty_string(value: Option<&Value>) -> Option<&str> {
    let s = value?.as_str()?;
    if s.is_empty() || s.len() > 512 {
        None
    } else {
        Some(s)
    }
}

#[allow(clippy::too_many_arguments)]
fn replay_record(
    record: &CachedRecord,
    file_index: usize,
    since: DateTime<Utc>,
    now: DateTime<Utc>,
    wall_now: DateTime<Utc>,
    files: &mut [ScannedFile],
    messages: &mut HashMap<String, Message>,
    truncated: &mut bool,
) {
    if record.flags & FLAG_INVALID_TIMESTAMP != 0 {
        *truncated = true;
        return;
    }
    let Some(timestamp) = record.timestamp() else {
        *truncated = true;
        return;
    };
    if timestamp > now {
        // Entries after an audit's frozen upper bound are simply outside its period.
        if timestamp > wall_now {
            *truncated = true;
        }
        return;
    }
    if timestamp < since {
        return;
    }
    if record.flags & FLAG_INVALID_COUNTER != 0 {
        *truncated = true;
        return;
    }
    if record.flags & FLAG_FOUND_COUNTER == 0 {
        return;
    }
    if record.flags & FLAG_MISSING_COUNTER != 0 {
        *truncated = true;
    }
    let Some(ref identity) = record.identity else {
        *truncated = true;
        return;
    };
    files[file_index].has_usage = true;
    if let Some(existing) = messages.get_mut(identity) {
        existing.tokens.merge_maximum(&record.tokens);
        if timestamp < existing.date {
            existing.date = timestamp;
        }
        if older_owner(files, file_index, existing.owner) {
            existing.owner = file_index;
        }
        existing.is_subagent = existing.is_subagent || files[file_index].is_subagent();
    } else if messages.len() < MAXIMUM_MESSAGES {
        messages.insert(
            identity.clone(),
            Message {
                tokens: record.tokens,
                date: timestamp,
                owner: file_index,
                is_subagent: files[file_index].is_subagent(),
            },
        );
    } else {
        *truncated = true;
    }
}

fn older_owner(files: &[ScannedFile], lhs: usize, rhs: usize) -> bool {
    if files[lhs].created != files[rhs].created {
        files[lhs].created < files[rhs].created
    } else {
        files[lhs].path_str < files[rhs].path_str
    }
}

/// Checks every component of `path` using `lstat`, rejecting symlinks and traversal components.
pub(crate) fn safe_directory(path: &Path) -> bool {
    if !path.is_absolute() {
        return false;
    }
    let mut current = PathBuf::from("/");
    for component in path.components() {
        match component {
            Component::RootDir => {}
            Component::Normal(part) => {
                current.push(part);
                let Ok(meta) = fs::symlink_metadata(&current) else {
                    return false;
                };
                if !meta.file_type().is_dir() {
                    return false;
                }
            }
            Component::CurDir | Component::ParentDir | Component::Prefix(_) => return false,
        }
    }
    true
}

fn system_time_to_utc(st: SystemTime) -> Option<DateTime<Utc>> {
    match st.duration_since(UNIX_EPOCH) {
        Ok(d) => DateTime::from_timestamp(d.as_secs() as i64, d.subsec_nanos()),
        Err(e) => {
            let d = e.duration();
            let secs = -(d.as_secs() as i64);
            if d.subsec_nanos() == 0 {
                DateTime::from_timestamp(secs, 0)
            } else {
                DateTime::from_timestamp(secs - 1, 1_000_000_000 - d.subsec_nanos())
            }
        }
    }
}

fn local_naive_date(dt: DateTime<Utc>, tz: CalendarTimeZone) -> NaiveDate {
    match tz {
        CalendarTimeZone::Local => dt.with_timezone(&Local).date_naive(),
        CalendarTimeZone::Fixed(offset) => dt.with_timezone(&offset).date_naive(),
    }
}

pub fn start_of_day(dt: DateTime<Utc>, tz: CalendarTimeZone) -> DateTime<Utc> {
    start_of_day_for_naive(local_naive_date(dt, tz), tz)
}

fn start_of_day_for_naive(date: NaiveDate, tz: CalendarTimeZone) -> DateTime<Utc> {
    let midnight = date.and_hms_opt(0, 0, 0).expect("valid midnight");
    match tz {
        CalendarTimeZone::Local => {
            if let Some(dt) = Local.from_local_datetime(&midnight).earliest() {
                dt.with_timezone(&Utc)
            } else {
                // Midnight falls in a DST spring-forward gap; find the earliest valid local instant on that day.
                for hour in 1..=3 {
                    let candidate = date.and_hms_opt(hour, 0, 0).expect("valid hour");
                    if let Some(dt) = Local.from_local_datetime(&candidate).earliest() {
                        return dt.with_timezone(&Utc);
                    }
                }
                DateTime::<Utc>::from_naive_utc_and_offset(midnight, Utc)
            }
        }
        CalendarTimeZone::Fixed(offset) => offset
            .from_local_datetime(&midnight)
            .single()
            .map(|dt| dt.with_timezone(&Utc))
            .unwrap_or_else(|| {
                DateTime::<Utc>::from_naive_utc_and_offset(
                    midnight - Duration::seconds(i64::from(offset.local_minus_utc())),
                    Utc,
                )
            }),
    }
}

fn format_title_date(dt: DateTime<Utc>, tz: CalendarTimeZone) -> String {
    const MONTHS: [&str; 12] = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ];
    let (year, month, day, hour24, minute) = match tz {
        CalendarTimeZone::Local => {
            let l = dt.with_timezone(&Local);
            (l.year(), l.month(), l.day(), l.hour(), l.minute())
        }
        CalendarTimeZone::Fixed(offset) => {
            let l = dt.with_timezone(&offset);
            (l.year(), l.month(), l.day(), l.hour(), l.minute())
        }
    };
    let month_name = MONTHS[(month.saturating_sub(1) as usize).min(11)];
    let (hour12, suffix) = match hour24 {
        0 => (12, "AM"),
        1..=11 => (hour24, "AM"),
        12 => (12, "PM"),
        _ => (hour24 - 12, "PM"),
    };
    format!("{month_name} {day}, {year} at {hour12}:{minute:02} {suffix}")
}

// ---------------------------------------------------------------------------
// Minimal dependency-free standard Base64 encoder/decoder for cache storage
// ---------------------------------------------------------------------------

const B64_TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

fn base64_encode(input: &[u8]) -> String {
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b0 = chunk[0];
        let b1 = if chunk.len() > 1 { chunk[1] } else { 0 };
        let b2 = if chunk.len() > 2 { chunk[2] } else { 0 };
        let triple = ((b0 as u32) << 16) | ((b1 as u32) << 8) | (b2 as u32);
        out.push(B64_TABLE[((triple >> 18) & 0x3F) as usize] as char);
        out.push(B64_TABLE[((triple >> 12) & 0x3F) as usize] as char);
        if chunk.len() > 1 {
            out.push(B64_TABLE[((triple >> 6) & 0x3F) as usize] as char);
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(B64_TABLE[(triple & 0x3F) as usize] as char);
        } else {
            out.push('=');
        }
    }
    out
}

fn base64_decode(input: &str) -> Option<Vec<u8>> {
    let bytes = input.as_bytes();
    if bytes.is_empty() {
        return Some(Vec::new());
    }
    if !bytes.len().is_multiple_of(4) {
        return None;
    }
    let decode_val = |b: u8| -> Option<u8> {
        match b {
            b'A'..=b'Z' => Some(b - b'A'),
            b'a'..=b'z' => Some(b - b'a' + 26),
            b'0'..=b'9' => Some(b - b'0' + 52),
            b'+' => Some(62),
            b'/' => Some(63),
            _ => None,
        }
    };
    let mut out = Vec::with_capacity((bytes.len() / 4) * 3);
    for (idx, chunk) in bytes.as_chunks::<4>().0.iter().enumerate() {
        let is_last = (idx + 1) * 4 == bytes.len();
        let v0 = decode_val(chunk[0])?;
        let v1 = decode_val(chunk[1])?;
        let pad2 = chunk[2] == b'=';
        let pad3 = chunk[3] == b'=';
        if (pad2 || pad3) && !is_last {
            return None;
        }
        if pad2 && !pad3 {
            return None;
        }
        let v2 = if pad2 { 0 } else { decode_val(chunk[2])? };
        let v3 = if pad3 { 0 } else { decode_val(chunk[3])? };
        out.push((v0 << 2) | (v1 >> 4));
        if !pad2 {
            out.push((v1 << 4) | (v2 >> 2));
        }
        if !pad3 {
            out.push((v2 << 6) | v3);
        }
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::profile::ProfileStore;
    use serde_json::json;
    use std::os::unix::fs::symlink;

    const SESSION_A: &str = "11111111-1111-4111-8111-111111111111";
    const SESSION_B: &str = "22222222-2222-4222-8222-222222222222";
    const SESSION_C: &str = "33333333-3333-4333-8333-333333333333";

    fn now_ts() -> DateTime<Utc> {
        DateTime::parse_from_rfc3339("2026-09-08T12:00:00Z")
            .unwrap()
            .with_timezone(&Utc)
    }

    fn utc_tz() -> CalendarTimeZone {
        CalendarTimeZone::Fixed(FixedOffset::east_opt(0).unwrap())
    }

    fn fixture_root() -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let canonical = fs::canonicalize(dir.path()).unwrap();
        (dir, canonical)
    }

    fn make_profile(name: &str, root: &Path) -> Profile {
        Profile::new(
            format!("claude-{name}"),
            root.join(name).to_string_lossy().into_owned(),
        )
    }

    fn assistant_line(
        id: Option<&str>,
        usage: Value,
        timestamp: &str,
        request: Option<&str>,
        include_all: bool,
    ) -> String {
        let mut counters = if include_all {
            json!({
                "input_tokens": 0,
                "output_tokens": 0,
                "cache_read_input_tokens": 0,
                "cache_creation_input_tokens": 0,
            })
        } else {
            json!({})
        };
        if let (Some(dst), Some(src)) = (counters.as_object_mut(), usage.as_object()) {
            for (k, v) in src {
                dst.insert(k.clone(), v.clone());
            }
        }
        let mut message = json!({
            "role": "assistant",
            "usage": counters,
            "content": [{"type": "text", "text": "DO NOT DISPLAY PRIVATE PROMPT CONTENT"}],
        });
        if let Some(id) = id {
            message["id"] = json!(id);
        }
        let mut record = json!({
            "type": "assistant",
            "message": message,
            "timestamp": timestamp,
            "sessionId": SESSION_A,
            "cwd": "/Users/tester/Project With Spaces",
        });
        if let Some(req) = request {
            record["requestId"] = json!(req);
        }
        record.to_string()
    }

    fn set_file_mtime(path: &Path, dt: DateTime<Utc>) {
        let cpath = std::ffi::CString::new(path.to_str().unwrap()).unwrap();
        let ts = libc::timespec {
            tv_sec: dt.timestamp(),
            tv_nsec: dt.timestamp_subsec_nanos() as libc::c_long,
        };
        let times = [ts, ts];
        unsafe {
            libc::utimensat(libc::AT_FDCWD, cpath.as_ptr(), times.as_ptr(), 0);
        }
    }

    fn write_session(
        lines: &[String],
        profile: &Profile,
        session: &str,
        project: &str,
        modified: Option<DateTime<Utc>>,
        trailing_newline: bool,
    ) -> PathBuf {
        let dir = Path::new(&profile.config_directory)
            .join("projects")
            .join(project);
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join(format!("{session}.jsonl"));
        let mut text = lines.join("\n");
        if trailing_newline {
            text.push('\n');
        }
        fs::write(&path, text).unwrap();
        set_file_mtime(&path, modified.unwrap_or_else(now_ts));
        path
    }

    fn scan_utc(profiles: &[Profile], since: Option<DateTime<Utc>>) -> AnalyticsSnapshot {
        let now = now_ts();
        SessionAnalytics::scan_with_options(
            profiles,
            since.unwrap_or_else(|| now - Duration::days(7)),
            now,
            now,
            utc_tz(),
            None,
        )
    }

    #[test]
    fn assistant_snapshots_merge_each_component_max() {
        let (_tmp, root) = fixture_root();
        let p = make_profile("one", &root);
        let ts = "2026-09-08T12:00:00Z";
        write_session(
            &[
                assistant_line(
                    Some("same-message"),
                    json!({"input_tokens": 100, "output_tokens": 2, "cache_read_input_tokens": 200, "cache_creation_input_tokens": 40}),
                    ts,
                    Some("same-request"),
                    true,
                ),
                assistant_line(
                    Some("same-message"),
                    json!({"input_tokens": 90, "output_tokens": 20, "cache_read_input_tokens": 180, "cache_creation_input_tokens": 30}),
                    ts,
                    Some("same-request"),
                    true,
                ),
                assistant_line(
                    Some("another-message"),
                    json!({"input_tokens": 5, "output_tokens": 6, "cache_read_input_tokens": 7, "cache_creation_input_tokens": 8}),
                    ts,
                    Some("same-request"),
                    true,
                ),
            ],
            &p,
            SESSION_A,
            "-Users-tester-project",
            None,
            true,
        );
        let result = scan_utc(&[p], None);
        assert!(!result.truncated);
        assert_eq!(result.totals, TokenTotals::new(105, 26, 207, 48));
        assert_eq!(result.totals.total(), 386);
        assert_eq!(result.sessions[0].tokens, result.totals);
        assert_eq!(result.profiles[0].tokens, result.totals);
        assert_eq!(result.daily.last().unwrap().tokens, 386);
    }

    #[test]
    fn copied_history_deduplicates_across_profiles_and_new_work_stays_with_target() {
        let (_tmp, root) = fixture_root();
        let old = make_profile("alpha", &root);
        let target = make_profile("beta", &root);
        let ts = "2026-09-08T12:00:00Z";
        let shared = assistant_line(
            Some("shared-message"),
            json!({"input_tokens": 10, "output_tokens": 20}),
            ts,
            None,
            true,
        );
        // Write old first so its creation/path precedes target.
        write_session(
            std::slice::from_ref(&shared),
            &old,
            SESSION_A,
            "-Users-tester-project",
            Some(now_ts() - Duration::hours(2)),
            true,
        );
        std::thread::sleep(StdDuration::from_millis(20));
        write_session(
            &[
                shared,
                assistant_line(
                    Some("new-message"),
                    json!({"input_tokens": 4, "output_tokens": 1}),
                    ts,
                    None,
                    true,
                ),
            ],
            &target,
            SESSION_B,
            "-Users-tester-project",
            Some(now_ts() - Duration::hours(1)),
            true,
        );

        let result = scan_utc(&[target.clone(), old.clone()], None);
        assert_eq!(result.sessions.len(), 2);
        let unique_ids: HashSet<String> = result.sessions.iter().map(SessionRecord::id).collect();
        assert_eq!(unique_ids.len(), 2);
        assert_eq!(result.totals.total(), 35);
        assert_eq!(
            result
                .profiles
                .iter()
                .find(|p| p.command == old.command)
                .unwrap()
                .tokens
                .total(),
            30
        );
        assert_eq!(
            result
                .profiles
                .iter()
                .find(|p| p.command == target.command)
                .unwrap()
                .tokens
                .total(),
            5
        );
        assert!(result.sessions.iter().all(|s| s.has_usage));
    }

    #[test]
    fn shared_config_and_projects_symlinks_produce_shared_history() {
        let (_tmp, root) = fixture_root();
        let default = Profile::new(
            "claude",
            root.join("default").to_string_lossy().into_owned(),
        );
        write_session(
            &[assistant_line(
                Some("shared-message"),
                json!({"input_tokens": 100, "output_tokens": 25}),
                "2026-09-08T12:00:00Z",
                None,
                true,
            )],
            &default,
            SESSION_A,
            "-Users-tester-project",
            None,
            true,
        );
        let first = make_profile("first", &root);
        let second = make_profile("second", &root);
        for alias in [&first, &second] {
            fs::create_dir_all(&alias.config_directory).unwrap();
            symlink(
                Path::new(&default.config_directory).join("projects"),
                Path::new(&alias.config_directory).join("projects"),
            )
            .unwrap();
        }

        // Single symlinked profile keeps its own attribution.
        let single = scan_utc(std::slice::from_ref(&first), None);
        assert_eq!(single.totals.total(), 125);
        assert!(!single.has_shared_history());
        assert_eq!(single.profiles[0].command, first.command);

        // Multiple profiles pointing at the same projects root merge into shared-history.
        let shared = scan_utc(&[default.clone(), first.clone(), second.clone()], None);
        assert!(!shared.truncated);
        assert!(shared.has_shared_history());
        assert_eq!(shared.totals.total(), 125);
        assert_eq!(shared.sessions.len(), 1);
        assert_eq!(shared.profiles.len(), 1);
        assert_eq!(shared.profiles[0].command, SHARED_PROFILE_COMMAND);

        // Adding an independent profile keeps both shared-history and the independent row.
        let independent = make_profile("independent", &root);
        write_session(
            &[assistant_line(
                Some("ind-msg"),
                json!({"input_tokens": 10}),
                "2026-09-08T12:00:00Z",
                None,
                true,
            )],
            &independent,
            SESSION_B,
            "-Users-tester-project",
            None,
            true,
        );
        let mixed = scan_utc(&[default, first, second, independent.clone()], None);
        assert_eq!(mixed.totals.total(), 135);
        let cmds: HashSet<&str> = mixed.profiles.iter().map(|p| p.command.as_str()).collect();
        assert!(cmds.contains(SHARED_PROFILE_COMMAND));
        assert!(cmds.contains(independent.command.as_str()));
    }

    #[test]
    fn local_calendar_day_buckets_respect_timezone_offset() {
        let (_tmp, root) = fixture_root();
        let p = make_profile("one", &root);
        // 2026-09-07T20:00:00Z is 2026-09-08T04:00:00+08:00 (next calendar day in UTC+8!).
        write_session(
            &[
                assistant_line(
                    Some("old"),
                    json!({"input_tokens": 1_000}),
                    "2026-08-01T12:00:00Z",
                    None,
                    true,
                ),
                assistant_line(
                    Some("utc-sep7-taipei-sep8"),
                    json!({"input_tokens": 10}),
                    "2026-09-07T20:00:00Z",
                    None,
                    true,
                ),
                assistant_line(
                    Some("sep8"),
                    json!({"input_tokens": 20}),
                    "2026-09-08T04:00:00Z",
                    None,
                    true,
                ),
            ],
            &p,
            SESSION_A,
            "-Users-tester-project",
            None,
            true,
        );

        let now = now_ts();
        let utc_res = SessionAnalytics::scan_with_options(
            std::slice::from_ref(&p),
            now - Duration::days(6),
            now,
            now,
            utc_tz(),
            None,
        );
        assert_eq!(utc_res.daily.len(), 7);
        assert_eq!(utc_res.daily[5].tokens, 10);
        assert_eq!(utc_res.daily[6].tokens, 20);

        let plus8 = CalendarTimeZone::Fixed(FixedOffset::east_opt(8 * 3600).unwrap());
        let taipei_res = SessionAnalytics::scan_with_options(
            &[p],
            start_of_day(now, plus8) - Duration::days(6),
            now,
            now,
            plus8,
            None,
        );
        assert_eq!(taipei_res.daily.len(), 7);
        assert_eq!(taipei_res.daily[5].tokens, 0);
        assert_eq!(taipei_res.daily[6].tokens, 30);
    }

    #[test]
    fn symlink_descendants_rejected_and_explicit_symlink_root_allowed() {
        let (_tmp, root) = fixture_root();
        let original = make_profile("original", &root);
        let real = write_session(
            &[assistant_line(
                Some("real"),
                json!({"input_tokens": 12}),
                "2026-09-08T12:00:00Z",
                None,
                true,
            )],
            &original,
            SESSION_A,
            "-Users-tester-project",
            None,
            true,
        );
        // Symlinked JSONL file inside project folder must be skipped.
        symlink(&real, real.parent().unwrap().join("duplicate.jsonl")).unwrap();
        // Symlinked project directory inside projects/ must be skipped.
        let outside = make_profile("outside", &root);
        let outside_file = write_session(
            &[assistant_line(
                Some("outside"),
                json!({"input_tokens": 999}),
                "2026-09-08T12:00:00Z",
                None,
                true,
            )],
            &outside,
            SESSION_B,
            "-Users-tester-project",
            None,
            true,
        );
        symlink(
            outside_file.parent().unwrap(),
            Path::new(&original.config_directory)
                .join("projects")
                .join("linked-project"),
        )
        .unwrap();

        // Explicit symlinked config root works without changing credential service identity.
        let alias_path = root.join("imported-link");
        symlink(&original.config_directory, &alias_path).unwrap();
        let imported = Profile::new("claude-imported", alias_path.to_string_lossy().into_owned());
        let result = scan_utc(std::slice::from_ref(&imported), None);
        assert_eq!(result.totals.total(), 12);
        assert_eq!(result.sessions.len(), 1);
        assert_eq!(result.sessions[0].file_path, real.to_string_lossy());
        assert_eq!(result.sessions[0].profile_command, imported.command);
        assert!(!result.truncated);
        assert_ne!(
            ProfileStore::service_name(&imported),
            ProfileStore::service_name(&original)
        );
        assert_eq!(scan_utc(&[imported, original], None).totals.total(), 12);
    }

    #[test]
    fn subagents_and_workflows_fold_into_parent_and_orphans_count_in_aggregate() {
        let (_tmp, root) = fixture_root();
        let p = make_profile("one", &root);
        let ts = "2026-09-08T12:00:00Z";
        write_session(
            &[
                assistant_line(Some("parent"), json!({"input_tokens": 10}), ts, None, true),
                assistant_line(Some("shared"), json!({"input_tokens": 4}), ts, None, true),
            ],
            &p,
            SESSION_A,
            "-Users-tester-project",
            None,
            true,
        );
        let nested = format!("-Users-tester-project/{SESSION_A}/subagents");
        write_session(
            &[
                assistant_line(Some("child"), json!({"input_tokens": 20}), ts, None, true),
                assistant_line(Some("shared"), json!({"input_tokens": 6}), ts, None, true),
            ],
            &p,
            "agent-fixture",
            &nested,
            None,
            true,
        );
        write_session(
            &[assistant_line(
                Some("workflow"),
                json!({"input_tokens": 30}),
                ts,
                None,
                true,
            )],
            &p,
            "agent-workflow",
            &format!("{nested}/workflows/wf_fixture-123"),
            None,
            true,
        );
        write_session(
            &[assistant_line(
                Some("unrelated"),
                json!({"input_tokens": 999}),
                ts,
                None,
                true,
            )],
            &p,
            "ignored",
            &format!("{nested}/arbitrary/deeper"),
            None,
            true,
        );

        let result = scan_utc(std::slice::from_ref(&p), None);
        assert!(!result.truncated);
        assert_eq!(result.totals.total(), 66);
        assert_eq!(result.subagent_tokens.total(), 56);
        assert_eq!(result.sessions.len(), 1);
        assert_eq!(result.sessions[0].session_uuid, SESSION_A);
        assert_eq!(result.sessions[0].tokens.total(), 66);
        assert_eq!(result.scanned_files, 3);
        assert_eq!(result.eligible_files, 3);

        // Orphan subagent counts in aggregate without inventing a resume row.
        let p2 = make_profile("orphan", &root);
        write_session(
            &[assistant_line(
                Some("orphan"),
                json!({"input_tokens": 15}),
                ts,
                None,
                true,
            )],
            &p2,
            "agent-orphan",
            &format!("-Users-tester-project/{SESSION_B}/subagents"),
            None,
            true,
        );
        let orphan_res = scan_utc(&[p2], None);
        assert_eq!(orphan_res.totals.total(), 15);
        assert_eq!(orphan_res.subagent_tokens.total(), 15);
        assert!(orphan_res.sessions.is_empty());
        assert_eq!(orphan_res.profiles[0].sessions, 0);
    }

    #[test]
    fn malformed_future_overflow_missing_counters_and_unicode_escaped_usage() {
        let (_tmp, root) = fixture_root();
        let p = make_profile("one", &root);
        let ts = "2026-09-08T12:00:00Z";

        // Malformed lines, invalid numbers, missing counters, future record, valid record.
        write_session(
            &[
                "{incomplete-json".to_owned(),
                assistant_line(
                    Some("boolean"),
                    json!({"input_tokens": false}),
                    ts,
                    None,
                    true,
                ),
                assistant_line(
                    Some("negative"),
                    json!({"input_tokens": -1}),
                    ts,
                    None,
                    true,
                ),
                assistant_line(
                    Some("fraction"),
                    json!({"output_tokens": 1.5}),
                    ts,
                    None,
                    true,
                ),
                assistant_line(
                    Some("future"),
                    json!({"input_tokens": 999}),
                    "2200-01-01T00:00:00Z",
                    None,
                    true,
                ),
                assistant_line(None, json!({"input_tokens": 999}), ts, None, true),
                assistant_line(
                    Some("bad-date"),
                    json!({"input_tokens": 999}),
                    "not-a-date",
                    None,
                    true,
                ),
                assistant_line(
                    None,
                    json!({"input_tokens": 2, "output_tokens": 1}),
                    ts,
                    Some("req-1"),
                    true,
                ),
                assistant_line(
                    None,
                    json!({"input_tokens": 2, "output_tokens": 5}),
                    ts,
                    Some("req-1"),
                    true,
                ),
                assistant_line(
                    Some("partial-counters"),
                    json!({"input_tokens": 3}),
                    ts,
                    None,
                    false,
                ),
            ],
            &p,
            SESSION_A,
            "-Users-tester-project",
            None,
            false,
        );
        let res = scan_utc(std::slice::from_ref(&p), None);
        assert!(res.truncated);
        assert_eq!(res.totals.total(), 10);
        assert!(res.daily.iter().all(|d| d.day <= now_ts()));

        // Overflow saturates cleanly at i64::MAX.
        let p_ov = make_profile("overflow", &root);
        write_session(
            &[
                assistant_line(
                    Some("large"),
                    json!({"input_tokens": i64::MAX, "output_tokens": i64::MAX}),
                    ts,
                    None,
                    true,
                ),
                assistant_line(Some("more"), json!({"input_tokens": 2}), ts, None, true),
            ],
            &p_ov,
            SESSION_A,
            "-Users-tester-project",
            None,
            true,
        );
        let ov_res = scan_utc(&[p_ov], None);
        assert_eq!(ov_res.totals.input, i64::MAX);
        assert_eq!(ov_res.totals.total(), i64::MAX);
        assert_eq!(ov_res.daily.last().unwrap().tokens, i64::MAX);

        // Large Unicode-escaped usage key bypasses fast prefilter.
        let p_esc = make_profile("escaped", &root);
        let obj = json!({
            "type": "assistant",
            "timestamp": ts,
            "message": {
                "id": "escaped",
                "content": "x".repeat(5_000),
                "usage": {"input_tokens": 9, "output_tokens": 0, "cache_read_input_tokens": 0, "cache_creation_input_tokens": 0}
            }
        });
        let escaped = obj.to_string().replace("\"usage\"", "\"\\u0075sage\"");
        write_session(
            &[
                assistant_line(Some("meta"), json!({"input_tokens": 6}), ts, None, true),
                escaped,
            ],
            &p_esc,
            SESSION_A,
            "-Users-tester-project",
            None,
            true,
        );
        let esc_res = scan_utc(&[p_esc], None);
        assert!(!esc_res.truncated);
        assert_eq!(esc_res.totals.total(), 15);
    }

    #[test]
    fn unfinished_tail_and_frozen_historical_bound_do_not_set_partial() {
        let (_tmp, root) = fixture_root();
        let p = make_profile("one", &root);
        let through = Utc::now() - Duration::hours(1);
        let before_ts = (through - Duration::minutes(1)).to_rfc3339();
        let after_ts = (through + Duration::minutes(1)).to_rfc3339();
        write_session(
            &[
                assistant_line(
                    Some("included"),
                    json!({"input_tokens": 15}),
                    &before_ts,
                    None,
                    true,
                ),
                assistant_line(
                    Some("after-cutoff"),
                    json!({"input_tokens": 99}),
                    &after_ts,
                    None,
                    true,
                ),
                "{\"type\":\"assistant\",\"message\":{".to_owned(),
            ],
            &p,
            SESSION_A,
            "-Users-tester-project",
            Some(through),
            false,
        );
        let res = SessionAnalytics::scan_with_options(
            &[p],
            through - Duration::days(1),
            through,
            Utc::now(),
            utc_tz(),
            None,
        );
        assert!(!res.truncated);
        assert_eq!(res.totals.total(), 15);
        assert_eq!(res.scanned_files, 1);
    }

    #[test]
    fn incremental_cache_matches_full_scan_and_throttles_writes() {
        let (_tmp, root) = fixture_root();
        let p = make_profile("one", &root);
        let cache_path = root.join("cache/session-analytics-cache.json");
        let mut cache = SessionAnalyticsCache::new(Some(cache_path.clone()), StdDuration::ZERO);
        let now = now_ts();
        let since = now - Duration::days(7);

        let check = |step: &str, period: DateTime<Utc>, cache: &SessionAnalyticsCache| {
            let full = SessionAnalytics::scan_with_options(
                std::slice::from_ref(&p),
                period,
                now,
                now,
                utc_tz(),
                None,
            );
            let inc = SessionAnalytics::scan_with_options(
                std::slice::from_ref(&p),
                period,
                now,
                now,
                utc_tz(),
                Some(cache),
            );
            assert_eq!(inc, full, "mismatch at step: {step}");
        };

        let a = write_session(
            &[
                assistant_line(
                    Some("shared"),
                    json!({"input_tokens": 10}),
                    "2026-09-08T10:00:00Z",
                    None,
                    true,
                ),
                assistant_line(
                    Some("a1"),
                    json!({"output_tokens": 5}),
                    "2026-08-20T10:00:00Z",
                    None,
                    true,
                ),
            ],
            &p,
            SESSION_A,
            "-Users-tester-project",
            Some(now),
            true,
        );
        std::thread::sleep(StdDuration::from_millis(15));
        let b = write_session(
            &[assistant_line(
                Some("shared"),
                json!({"input_tokens": 12}),
                "2026-09-08T10:00:00Z",
                None,
                true,
            )],
            &p,
            SESSION_B,
            "-Users-tester-project",
            Some(now),
            true,
        );

        check("initial", since, &cache);
        check("warm unchanged", since, &cache);
        assert!(cache.last_read_bytes() < 1_024);

        // Append complete line.
        {
            let mut f = OpenOptions::new().append(true).open(&a).unwrap();
            writeln!(
                f,
                "{}",
                assistant_line(
                    Some("a2"),
                    json!({"input_tokens": 7}),
                    "2026-09-07T10:00:00Z",
                    None,
                    true
                )
            )
            .unwrap();
        }
        set_file_mtime(&a, now);
        check("appended line", since, &cache);

        // Append unfinished tail, then complete it, then terminate with newline.
        let partial = assistant_line(
            Some("b2"),
            json!({"output_tokens": 9}),
            "2026-09-08T11:00:00Z",
            None,
            true,
        );
        {
            let mut f = OpenOptions::new().append(true).open(&b).unwrap();
            f.write_all(&partial.as_bytes()[..40]).unwrap();
        }
        set_file_mtime(&b, now);
        check("unfinished tail", since, &cache);
        {
            let mut f = OpenOptions::new().append(true).open(&b).unwrap();
            f.write_all(&partial.as_bytes()[40..]).unwrap();
        }
        set_file_mtime(&b, now);
        check("completed without newline", since, &cache);
        {
            let mut f = OpenOptions::new().append(true).open(&b).unwrap();
            f.write_all(b"\n{not json}\n").unwrap();
        }
        set_file_mtime(&b, now);
        check("invalid line appended", since, &cache);

        // Truncate and rewrite in place (same inode).
        {
            let mut f = OpenOptions::new()
                .write(true)
                .truncate(true)
                .open(&a)
                .unwrap();
            writeln!(
                f,
                "{}",
                assistant_line(
                    Some("a3"),
                    json!({"input_tokens": 3}),
                    "2026-09-08T12:00:00Z",
                    None,
                    true
                )
            )
            .unwrap();
        }
        set_file_mtime(&a, now - Duration::seconds(60));
        check("rewritten in place", since, &cache);

        // Replace with new inode.
        fs::remove_file(&b).unwrap();
        write_session(
            &[assistant_line(
                Some("b3"),
                json!({"input_tokens": 4}),
                "2026-09-08T12:00:00Z",
                None,
                true,
            )],
            &p,
            SESSION_B,
            "-Users-tester-project",
            Some(now),
            true,
        );
        check("replaced inode", since, &cache);

        // Delete a and add c.
        fs::remove_file(&a).unwrap();
        check("deleted file", since, &cache);
        write_session(
            &[
                assistant_line(
                    Some("c1"),
                    json!({"cache_read_input_tokens": 40}),
                    "2026-08-01T10:00:00Z",
                    None,
                    true,
                ),
                assistant_line(
                    Some("b3"),
                    json!({"input_tokens": 6}),
                    "2026-09-08T12:00:00Z",
                    None,
                    true,
                ),
            ],
            &p,
            SESSION_C,
            "-Users-tester-project",
            Some(now),
            true,
        );
        check("new file", since, &cache);
        check("longer period", now - Duration::days(60), &cache);
        check("shorter period", now - Duration::hours(1), &cache);

        // Reload from disk and verify permissions and minimal read bytes.
        cache = SessionAnalyticsCache::new(Some(cache_path.clone()), StdDuration::ZERO);
        check("reloaded from disk", since, &cache);
        assert!(cache.last_read_bytes() < 1_024);
        assert_eq!(
            fs::metadata(&cache_path).unwrap().permissions().mode() & 0o777,
            0o600
        );

        // Corrupt cache file rebuilds cleanly.
        fs::write(&cache_path, b"not a valid cache").unwrap();
        cache = SessionAnalyticsCache::new(Some(cache_path.clone()), StdDuration::ZERO);
        check("corrupt cache rebuilt", since, &cache);

        // Throttled cache writes once, keeps later changes in memory.
        let throttled_path = root.join("cache/throttled.json");
        let throttled =
            SessionAnalyticsCache::new(Some(throttled_path.clone()), StdDuration::from_secs(3_600));
        check("throttled initial", since, &throttled);
        let initial_ino = fs::metadata(&throttled_path).unwrap().ino();
        let d = write_session(
            &[assistant_line(
                Some("d1"),
                json!({"input_tokens": 11}),
                "2026-09-08T12:00:00Z",
                None,
                true,
            )],
            &p,
            "44444444-4444-4444-8444-444444444444",
            "-Users-tester-project",
            Some(now),
            true,
        );
        let _ = d;
        check("throttled second scan", since, &throttled);
        assert_eq!(fs::metadata(&throttled_path).unwrap().ino(), initial_ino);
    }

    #[test]
    fn cached_records_pack_unpack_roundtrip() {
        let records = vec![
            CachedRecord {
                flags: 9,
                time_secs: 1_800_000_000,
                time_nanos: 123_456_789,
                tokens: TokenTotals::new(1, i64::MAX, 2, 3),
                identity: Some("message:é".to_owned()),
            },
            CachedRecord {
                flags: 1,
                time_secs: 0,
                time_nanos: 0,
                tokens: TokenTotals::default(),
                identity: None,
            },
        ];
        let packed = SessionAnalyticsCache::pack(&records);
        assert_eq!(SessionAnalyticsCache::unpack(&packed), Some(records));
        assert_eq!(SessionAnalyticsCache::unpack(&[1, 2, 3]), None);
    }

    #[test]
    fn no_usage_and_title_hides_conversation_content() {
        let (_tmp, root) = fixture_root();
        let p = make_profile("one", &root);
        write_session(
            &[
                r#"{"type":"user","cwd":"/Users/tester/Safe Project","message":{"content":"SECRET USER PROMPT"}}"#.to_owned(),
                r#"{"type":"summary","summary":"SECRET CONVERSATION SUMMARY"}"#.to_owned(),
                assistant_line(Some("no-counters"), json!({}), "2026-09-08T12:00:00Z", None, false),
            ],
            &p,
            SESSION_A,
            "-Users-tester-project",
            None,
            true,
        );
        let res = scan_utc(&[p], None);
        assert!(!res.truncated);
        let session = &res.sessions[0];
        assert!(!session.has_usage);
        assert_eq!(session.tokens.total(), 0);
        assert_eq!(
            session.project_path.as_deref(),
            Some("/Users/tester/Safe Project")
        );
        assert!(session.title.starts_with("Safe Project · "));
        assert!(!session.title.contains("SECRET"));
        assert!(!session.title.contains("PRIVATE"));
    }

    #[test]
    fn restored_old_mtime_and_missing_unresolved_profiles() {
        let (_tmp, root) = fixture_root();
        let restored = make_profile("restored", &root);
        let now = now_ts();
        write_session(
            &[assistant_line(
                Some("restored-msg"),
                json!({"input_tokens": 11}),
                "2026-09-08T12:00:00Z",
                None,
                true,
            )],
            &restored,
            SESSION_A,
            "-Users-tester-project",
            Some(now - Duration::days(40)),
            true,
        );
        let res = scan_utc(&[restored], None);
        assert!(!res.truncated);
        assert_eq!(res.totals.total(), 11);
        assert_eq!(res.scanned_files, 1);
        assert_eq!(res.eligible_files, 1);
        assert_eq!(res.sessions.len(), 1);

        let missing = make_profile("missing", &root);
        let unresolved = Profile::new("claude-unresolved", "");
        let empty = scan_utc(&[missing, unresolved], None);
        assert!(empty.sessions.is_empty());
        assert_eq!(empty.daily.len(), 8);
        assert!(empty.daily.iter().all(|d| d.tokens == 0));
        assert!(empty.profiles.is_empty());
        assert_eq!(empty.totals.total(), 0);
        assert!(!empty.truncated);
    }
}
