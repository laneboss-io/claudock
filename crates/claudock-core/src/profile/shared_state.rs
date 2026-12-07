use crate::MonitorError;
#[cfg(target_os = "macos")]
use crate::credentials::KEYCHAIN_WRITE_LIMIT;
use crate::credentials::{
    CREDENTIAL_SIZE_LIMIT, CredentialSource, CredentialStore, StoredCredentials,
};
use crate::oauth::{ClaudeCredentialLock, escape_json_ascii_utf16};
use crate::profile::{
    Profile, ProfileAuthKind, ProfileStore, ensure_private_directory, valid_path,
};
use fs2::FileExt;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use uuid::Uuid;

const MAX_CLAUDE_JSON_BYTES: u64 = 32 * 1024 * 1024;
const SHARED_STATE_LOCK_WAIT: Duration = Duration::from_secs(3);
const LAUNCH_SYNC_MTIME_MARGIN: Duration = Duration::from_secs(2);
const MAX_SYNC_META_BYTES: u64 = 1_048_576;

/// Per-profile top-level keys in `.claude.json` that MUST NEVER be overwritten
/// or copied between profiles (Claude Code login/account identity, org caches,
/// and per-account feature flags).
pub const ISOLATED_CLAUDE_JSON_KEYS: &[&str] = &[
    "oauthAccount",
    "primaryApiKey",
    "customApiKeyResponses",
    "claudeCodeFirstTokenDate",
    "cachedExtraUsageDisabledReason",
    "passesEligibilityCache",
    "passesLastSeenRemaining",
    "passesUpsellSeenCount",
    "orgModelDefaultCache",
    "penguinModeOrgEnabled",
    "modelAccessCache",
    "cachedFeatureFlags",
    "cachedFeatureFlagsAt",
    "cachedFeatureFlagsWithoutPlanAt",
    "cachedGrowthBookFeatures",
    "cachedGrowthBookFeaturesAt",
    "cachedExperimentData",
    "cachedExperimentFeatures",
    "userID",
];

const PROJECT_UNION_ARRAY_KEYS: &[&str] = &[
    "allowedTools",
    "disabledMcpServers",
    "disabledMcpjsonServers",
    "enabledMcpjsonServers",
    "mcpContextUris",
];

const PROJECT_OR_BOOL_KEYS: &[&str] = &[
    "hasTrustDialogAccepted",
    "hasClaudeMdExternalIncludesApproved",
    "hasClaudeMdExternalIncludesWarningShown",
    "dontCrawlDirectory",
];

/// Options controlling `SharedProfileWorkspace::sync_all`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SharedWorkspaceSyncOptions {
    pub dry_run: bool,
    pub sync_mcp_oauth: bool,
    pub backup_dir: Option<PathBuf>,
}

impl Default for SharedWorkspaceSyncOptions {
    fn default() -> Self {
        Self {
            dry_run: false,
            sync_mcp_oauth: true,
            backup_dir: None,
        }
    }
}

/// Summary returned by `SharedProfileWorkspace::sync_all`. Intentionally contains
/// only counts, paths, server names, and non-secret warnings — never tokens or secrets.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SharedWorkspaceSyncReport {
    pub dry_run: bool,
    pub profiles_scanned: usize,
    pub links_created: usize,
    pub entries_merged: usize,
    pub backups_created: usize,
    pub claude_json_updated: usize,
    #[serde(rename = "mcpOAuthUpdated")]
    pub mcp_oauth_updated: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub backup_directory: Option<String>,
    #[serde(default, rename = "mcpOAuthServers")]
    pub mcp_oauth_servers: Vec<String>,
    #[serde(default)]
    pub warnings: Vec<String>,
}

/// Returns `true` if `key` at the top level of `.claude.json` belongs strictly to one profile.
pub fn is_isolated_claude_json_key(key: &str) -> bool {
    ISOLATED_CLAUDE_JSON_KEYS.contains(&key)
}

/// Returns `true` if `key` inside `projects[<path>]` in `.claude.json` is per-profile telemetry
/// or session state and must not be synced across profiles.
pub fn is_isolated_project_key(key: &str) -> bool {
    key.starts_with("last") || key == "activeWorktreeSession"
}

/// Returns the `.claude.json` path used by Claude Code for `profile`.
/// The default `claude` profile reads `<home>/.claude.json`; all other Claude profiles read
/// `<configDirectory>/.claude.json`.
pub fn claude_json_path(profile: &Profile, home: &Path) -> PathBuf {
    if profile.command == "claude" {
        home.join(".claude.json")
    } else {
        PathBuf::from(&profile.config_directory).join(".claude.json")
    }
}

/// Returns `true` when `profile` is an eligible Claude profile for universal sharing
/// (excludes Codex profiles, legacy external Vertex wrappers, and unresolved entries).
pub(crate) fn is_sharable_claude_profile(profile: &Profile) -> bool {
    profile.auth_kind != ProfileAuthKind::Codex
        && !profile.is_vertex
        && profile.discovery_note.is_none()
        && valid_path(&profile.config_directory)
}

/// Acquires `<claudock_dir>/.shared-state-lock` exclusively for up to 3 seconds.
pub(crate) struct SharedStateLock {
    file: File,
}

impl SharedStateLock {
    pub(crate) fn acquire(home: &Path) -> Result<Self, MonitorError> {
        let dir = ProfileStore::directory(home);
        ensure_private_directory(&dir)?;
        let lock_path = dir.join(".shared-state-lock");
        let file = OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC)
            .open(&lock_path)?;
        let meta = file.metadata()?;
        if !meta.is_file() || meta.nlink() != 1 || meta.uid() != unsafe { libc::geteuid() } {
            return Err(MonitorError::Io("shared state lock is unsafe".to_owned()));
        }
        file.set_permissions(fs::Permissions::from_mode(0o600))?;
        let deadline = Instant::now() + SHARED_STATE_LOCK_WAIT;
        loop {
            match FileExt::try_lock_exclusive(&file) {
                Ok(()) => return Ok(Self { file }),
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    if Instant::now() >= deadline {
                        return Err(MonitorError::Io(
                            "shared workspace sync is busy; try again shortly".to_owned(),
                        ));
                    }
                    thread::sleep(Duration::from_millis(20));
                }
                Err(e) => return Err(MonitorError::Io(e.to_string())),
            }
        }
    }
}

impl Drop for SharedStateLock {
    fn drop(&mut self) {
        let _ = self.file.unlock();
    }
}

// ---------------------------------------------------------------------------
// Layer 2: `.claude.json` Shared Settings & MCP Synchronization
// ---------------------------------------------------------------------------

struct ClaudeJsonSnapshot {
    profile_index: usize,
    profile_label: String,
    path: PathBuf,
    mtime: SystemTime,
    existed: bool,
    root: Map<String, Value>,
}

enum ReadJsonStatus {
    Missing,
    Loaded {
        root: Map<String, Value>,
        mtime: SystemTime,
    },
    Skipped(String),
}

fn read_claude_json(path: &Path) -> ReadJsonStatus {
    let file = match OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC)
        .open(path)
    {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            if fs::symlink_metadata(path).is_ok() {
                return ReadJsonStatus::Skipped(format!(
                    "skipped {}: refused to follow symlink",
                    path.display()
                ));
            }
            return ReadJsonStatus::Missing;
        }
        Err(e) if e.raw_os_error() == Some(libc::ELOOP) => {
            return ReadJsonStatus::Skipped(format!(
                "skipped {}: refused to follow symlink",
                path.display()
            ));
        }
        Err(e) => {
            return ReadJsonStatus::Skipped(format!(
                "skipped {}: could not read ({e})",
                path.display()
            ));
        }
    };
    let meta = match file.metadata() {
        Ok(m) => m,
        Err(e) => {
            return ReadJsonStatus::Skipped(format!(
                "skipped {}: could not stat ({e})",
                path.display()
            ));
        }
    };
    if !meta.is_file() {
        return ReadJsonStatus::Skipped(format!("skipped {}: not a regular file", path.display()));
    }
    if meta.len() > MAX_CLAUDE_JSON_BYTES {
        return ReadJsonStatus::Skipped(format!(
            "skipped {}: exceeds 32 MiB limit",
            path.display()
        ));
    }
    let mtime = meta.modified().unwrap_or(UNIX_EPOCH);
    let mut data = Vec::with_capacity((meta.len() as usize).min(65_536));
    if let Err(e) = file.take(MAX_CLAUDE_JSON_BYTES + 1).read_to_end(&mut data) {
        return ReadJsonStatus::Skipped(format!("skipped {}: read failed ({e})", path.display()));
    }
    if data.len() as u64 > MAX_CLAUDE_JSON_BYTES {
        return ReadJsonStatus::Skipped(format!(
            "skipped {}: exceeds 32 MiB limit",
            path.display()
        ));
    }
    if data.iter().all(|b| b.is_ascii_whitespace()) {
        return ReadJsonStatus::Loaded {
            root: Map::new(),
            mtime,
        };
    }
    match serde_json::from_slice::<Value>(&data) {
        Ok(Value::Object(map)) => ReadJsonStatus::Loaded { root: map, mtime },
        Ok(_) => ReadJsonStatus::Skipped(format!(
            "skipped {}: top-level JSON is not an object",
            path.display()
        )),
        Err(_) => ReadJsonStatus::Skipped(format!(
            "skipped {}: malformed JSON (preserved untouched)",
            path.display()
        )),
    }
}

fn stat_claude_json_mtime(path: &Path) -> Option<SystemTime> {
    let meta = fs::symlink_metadata(path).ok()?;
    if !meta.file_type().is_file() {
        return None;
    }
    meta.modified().ok()
}

fn write_claude_json_atomic(path: &Path, root: &Map<String, Value>) -> Result<(), MonitorError> {
    let parent = path
        .parent()
        .ok_or_else(|| MonitorError::Io("missing parent directory for .claude.json".to_owned()))?;
    if !parent.is_dir() {
        return Err(MonitorError::Io(format!(
            "parent directory does not exist for {}",
            path.display()
        )));
    }
    if let Ok(meta) = fs::symlink_metadata(path)
        && meta.file_type().is_symlink()
    {
        return Err(MonitorError::Io(format!(
            "refused to overwrite symlink {}",
            path.display()
        )));
    }
    let mut encoded = serde_json::to_vec_pretty(&Value::Object(root.clone()))?;
    encoded.push(b'\n');
    if encoded.len() as u64 > MAX_CLAUDE_JSON_BYTES {
        return Err(MonitorError::Io(
            "merged .claude.json exceeds 32 MiB limit".to_owned(),
        ));
    }

    let tmp = parent.join(format!(".claude.json.claudock-tmp-{}", Uuid::new_v4()));
    let mut file = OpenOptions::new()
        .create_new(true)
        .write(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(&tmp)?;
    let write_res = (|| -> std::io::Result<()> {
        file.write_all(&encoded)?;
        file.set_permissions(fs::Permissions::from_mode(0o600))?;
        file.sync_all()?;
        Ok(())
    })();
    drop(file);
    if let Err(err) = write_res {
        let _ = fs::remove_file(&tmp);
        return Err(err.into());
    }
    // Re-check destination isn't a symlink right before rename.
    if let Ok(meta) = fs::symlink_metadata(path)
        && meta.file_type().is_symlink()
    {
        let _ = fs::remove_file(&tmp);
        return Err(MonitorError::Io(format!(
            "refused to overwrite symlink {}",
            path.display()
        )));
    }
    if let Err(err) = fs::rename(&tmp, path) {
        let _ = fs::remove_file(&tmp);
        return Err(err.into());
    }
    if let Ok(dir_fd) = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_CLOEXEC)
        .open(parent)
    {
        let _ = dir_fd.sync_all();
    }
    Ok(())
}

/// Synchronizes shared `.claude.json` settings & MCP config across all Claude profiles.
pub fn sync_claude_json_all(
    profiles: &[Profile],
    home: &Path,
    dry_run: bool,
    report: &mut SharedWorkspaceSyncReport,
) {
    let snapshots = collect_claude_json_snapshots(profiles, home, None, None, report);
    if snapshots.is_empty() {
        return;
    }
    let merged = merge_claude_json_snapshots(&snapshots);
    apply_merged_claude_json(&snapshots, &merged, None, dry_run, report);
    if !dry_run {
        record_sync_timestamps(home, profiles, None);
    }
}

/// Fast pre-launch `.claude.json` sync for `target`: reads `~/.claude.json`, `target`'s
/// `.claude.json`, and any other profile whose `.claude.json` is newer than `target`'s last sync
/// timestamp (with a 2s margin for coarse filesystem mtimes). Updates `target`'s `.claude.json`
/// (and `~/.claude.json` if `target` introduced newer shared settings).
pub fn sync_claude_json_for_launch(
    target: &Profile,
    all_profiles: &[Profile],
    home: &Path,
    report: &mut SharedWorkspaceSyncReport,
) {
    let last_sync = read_last_sync_time(home, target);
    let target_path = claude_json_path(target, home);
    let default_path = home.join(".claude.json");

    let mut profiles_to_consider: Vec<Profile> = all_profiles
        .iter()
        .filter(|p| is_sharable_claude_profile(p))
        .cloned()
        .collect();
    if !profiles_to_consider
        .iter()
        .any(|p| claude_json_path(p, home) == target_path)
    {
        profiles_to_consider.push(target.clone());
    }

    let snapshots = collect_claude_json_snapshots(
        &profiles_to_consider,
        home,
        Some(&target_path),
        last_sync,
        report,
    );
    if snapshots.is_empty() {
        return;
    }
    let merged = merge_claude_json_snapshots(&snapshots);

    let mut write_targets = BTreeSet::new();
    write_targets.insert(target_path);
    if profiles_to_consider
        .iter()
        .any(|p| p.command == "claude" && claude_json_path(p, home) == default_path)
    {
        write_targets.insert(default_path);
    }

    apply_merged_claude_json(&snapshots, &merged, Some(&write_targets), false, report);
    record_sync_timestamps(home, std::slice::from_ref(target), Some(SystemTime::now()));
}

fn collect_claude_json_snapshots(
    profiles: &[Profile],
    home: &Path,
    always_include_path: Option<&Path>,
    other_since: Option<SystemTime>,
    report: &mut SharedWorkspaceSyncReport,
) -> Vec<ClaudeJsonSnapshot> {
    let default_path = home.join(".claude.json");
    let mut seen_paths = BTreeSet::new();
    let mut snapshots = Vec::new();

    for (idx, profile) in profiles.iter().enumerate() {
        if !is_sharable_claude_profile(profile) {
            continue;
        }
        let path = claude_json_path(profile, home);
        if !seen_paths.insert(path.clone()) {
            continue;
        }
        let is_always = always_include_path.is_some_and(|p| p == path) || path == default_path;
        if !is_always && let Some(since) = other_since {
            match stat_claude_json_mtime(&path) {
                Some(mtime) => {
                    let threshold = since
                        .checked_sub(LAUNCH_SYNC_MTIME_MARGIN)
                        .unwrap_or(UNIX_EPOCH);
                    if mtime < threshold {
                        continue;
                    }
                }
                None => continue,
            }
        }

        match read_claude_json(&path) {
            ReadJsonStatus::Loaded { root, mtime } => {
                snapshots.push(ClaudeJsonSnapshot {
                    profile_index: idx,
                    profile_label: profile.command.clone(),
                    path,
                    mtime,
                    existed: true,
                    root,
                });
            }
            ReadJsonStatus::Missing => {
                // Keep missing snapshots only if their parent dir exists so we can populate them
                // when other profiles contribute shared settings.
                if path.parent().is_some_and(Path::is_dir) {
                    snapshots.push(ClaudeJsonSnapshot {
                        profile_index: idx,
                        profile_label: profile.command.clone(),
                        path,
                        mtime: UNIX_EPOCH,
                        existed: false,
                        root: Map::new(),
                    });
                }
            }
            ReadJsonStatus::Skipped(msg) => {
                report.warnings.push(format!("{}: {msg}", profile.command));
            }
        }
    }

    snapshots
}

struct MergedClaudeJson {
    top_level: Map<String, Value>,
    projects: BTreeMap<String, Map<String, Value>>,
}

impl MergedClaudeJson {
    fn is_empty(&self) -> bool {
        self.top_level.is_empty() && self.projects.is_empty()
    }
}

fn merge_claude_json_snapshots(snapshots: &[ClaudeJsonSnapshot]) -> MergedClaudeJson {
    // Sort ascending by (mtime, profile_index) so iterating in order lets strictly newer mtime win
    // on scalar/key conflicts while preserving deterministic oldest-to-newest order for set unions.
    let mut order: Vec<usize> = (0..snapshots.len())
        .filter(|&i| snapshots[i].existed)
        .collect();
    order.sort_by(|&a, &b| {
        snapshots[a]
            .mtime
            .cmp(&snapshots[b].mtime)
            .then_with(|| snapshots[a].profile_index.cmp(&snapshots[b].profile_index))
    });

    let mut top_level: Map<String, Value> = Map::new();
    let mut merged_mcp_servers: Map<String, Value> = Map::new();
    let mut had_mcp_servers = false;
    let mut merged_projects: BTreeMap<String, Map<String, Value>> = BTreeMap::new();

    for idx in order {
        let root = &snapshots[idx].root;
        for (key, value) in root {
            if is_isolated_claude_json_key(key) {
                continue;
            }
            match key.as_str() {
                "mcpServers" => {
                    if let Some(servers) = value.as_object() {
                        had_mcp_servers = true;
                        for (srv_name, srv_cfg) in servers {
                            merged_mcp_servers.insert(srv_name.clone(), srv_cfg.clone());
                        }
                    }
                }
                "projects" => {
                    if let Some(projects_obj) = value.as_object() {
                        for (proj_path, proj_val) in projects_obj {
                            if let Some(proj_map) = proj_val.as_object() {
                                merge_project_entry(&mut merged_projects, proj_path, proj_map);
                            }
                        }
                    }
                }
                "githubRepoPaths" => {
                    merge_github_repo_paths(&mut top_level, value);
                }
                "claudeAiMcpEverConnected" => {
                    merge_union_value(&mut top_level, key, value);
                }
                _ => {
                    top_level.insert(key.clone(), value.clone());
                }
            }
        }
    }

    if had_mcp_servers {
        top_level.insert("mcpServers".to_owned(), Value::Object(merged_mcp_servers));
    }

    // Drop any project entries that had zero shared keys (only telemetry keys).
    merged_projects.retain(|_, proj_map| !proj_map.is_empty());

    MergedClaudeJson {
        top_level,
        projects: merged_projects,
    }
}

fn merge_project_entry(
    merged_projects: &mut BTreeMap<String, Map<String, Value>>,
    proj_path: &str,
    src_map: &Map<String, Value>,
) {
    let mut shared_entries: Vec<(&String, &Value)> = src_map
        .iter()
        .filter(|(k, _)| !is_isolated_project_key(k))
        .collect();
    if shared_entries.is_empty() {
        return;
    }
    shared_entries.sort_by(|a, b| a.0.cmp(b.0));

    let target = merged_projects.entry(proj_path.to_owned()).or_default();

    for (key, value) in shared_entries {
        if key == "mcpServers" {
            if let Some(src_servers) = value.as_object() {
                let dst_servers = target
                    .entry("mcpServers".to_owned())
                    .or_insert_with(|| Value::Object(Map::new()));
                if let Some(dst_obj) = dst_servers.as_object_mut() {
                    for (srv_name, srv_cfg) in src_servers {
                        dst_obj.insert(srv_name.clone(), srv_cfg.clone());
                    }
                } else {
                    *dst_servers = Value::Object(src_servers.clone());
                }
            }
        } else if PROJECT_UNION_ARRAY_KEYS.contains(&key.as_str()) {
            merge_array_union_into(target, key, value);
        } else if PROJECT_OR_BOOL_KEYS.contains(&key.as_str()) {
            if let Some(flag) = value.as_bool() {
                let current = target.get(key).and_then(Value::as_bool).unwrap_or(false);
                target.insert(key.clone(), Value::Bool(current || flag));
            } else {
                target.insert(key.clone(), value.clone());
            }
        } else {
            target.insert(key.clone(), value.clone());
        }
    }
}

fn merge_github_repo_paths(top_level: &mut Map<String, Value>, value: &Value) {
    match value {
        Value::Object(src_map) => {
            let entry = top_level
                .entry("githubRepoPaths".to_owned())
                .or_insert_with(|| Value::Object(Map::new()));
            if let Some(dst_map) = entry.as_object_mut() {
                for (repo, paths_val) in src_map {
                    if paths_val.is_array() {
                        merge_array_union_into(dst_map, repo, paths_val);
                    } else {
                        dst_map.insert(repo.clone(), paths_val.clone());
                    }
                }
            } else {
                *entry = Value::Object(src_map.clone());
            }
        }
        Value::Array(_) => merge_array_union_into(top_level, "githubRepoPaths", value),
        other => {
            top_level.insert("githubRepoPaths".to_owned(), other.clone());
        }
    }
}

fn merge_union_value(target: &mut Map<String, Value>, key: &str, value: &Value) {
    match value {
        Value::Array(_) => merge_array_union_into(target, key, value),
        Value::Object(src_map) => {
            let entry = target
                .entry(key.to_owned())
                .or_insert_with(|| Value::Object(Map::new()));
            if let Some(dst_map) = entry.as_object_mut() {
                for (k, v) in src_map {
                    dst_map.insert(k.clone(), v.clone());
                }
            } else {
                *entry = Value::Object(src_map.clone());
            }
        }
        Value::Bool(flag) => {
            let current = target.get(key).and_then(Value::as_bool).unwrap_or(false);
            target.insert(key.to_owned(), Value::Bool(current || *flag));
        }
        other => {
            target.insert(key.to_owned(), other.clone());
        }
    }
}

fn merge_array_union_into(target: &mut Map<String, Value>, key: &str, value: &Value) {
    let Some(src_items) = value.as_array() else {
        target.insert(key.to_owned(), value.clone());
        return;
    };
    let dst = target
        .entry(key.to_owned())
        .or_insert_with(|| Value::Array(Vec::new()));
    if let Some(dst_items) = dst.as_array_mut() {
        for item in src_items {
            if !dst_items.contains(item) {
                dst_items.push(item.clone());
            }
        }
    } else {
        let mut deduped = Vec::with_capacity(src_items.len());
        for item in src_items {
            if !deduped.contains(item) {
                deduped.push(item.clone());
            }
        }
        *dst = Value::Array(deduped);
    }
}

fn apply_merged_claude_json(
    snapshots: &[ClaudeJsonSnapshot],
    merged: &MergedClaudeJson,
    only_paths: Option<&BTreeSet<PathBuf>>,
    dry_run: bool,
    report: &mut SharedWorkspaceSyncReport,
) {
    if merged.is_empty() {
        return;
    }

    for snap in snapshots {
        if let Some(filter) = only_paths
            && !filter.contains(&snap.path)
        {
            continue;
        }

        let mut next = snap.root.clone();

        // Apply shared top-level keys (never touching isolated keys).
        for (key, value) in &merged.top_level {
            if is_isolated_claude_json_key(key) || key == "projects" {
                continue;
            }
            next.insert(key.clone(), value.clone());
        }

        // Apply merged shared project keys while preserving each profile's isolated per-project keys.
        if !merged.projects.is_empty() {
            let projects_val = next
                .entry("projects".to_owned())
                .or_insert_with(|| Value::Object(Map::new()));
            if !projects_val.is_object() {
                *projects_val = Value::Object(Map::new());
            }
            if let Some(projects_map) = projects_val.as_object_mut() {
                for (proj_path, shared_proj) in &merged.projects {
                    let entry = projects_map
                        .entry(proj_path.clone())
                        .or_insert_with(|| Value::Object(Map::new()));
                    if !entry.is_object() {
                        *entry = Value::Object(Map::new());
                    }
                    if let Some(proj_obj) = entry.as_object_mut() {
                        for (k, v) in shared_proj {
                            if !is_isolated_project_key(k) {
                                proj_obj.insert(k.clone(), v.clone());
                            }
                        }
                    }
                }
            }
        }

        let changed = !snap.existed
            || canonical_json_value(&Value::Object(snap.root.clone()))
                != canonical_json_value(&Value::Object(next.clone()));
        if !changed {
            continue;
        }

        if dry_run {
            report.claude_json_updated += 1;
            continue;
        }

        match write_claude_json_atomic(&snap.path, &next) {
            Ok(()) => {
                report.claude_json_updated += 1;
            }
            Err(err) => {
                report.warnings.push(format!(
                    "{}: could not update .claude.json ({err})",
                    snap.profile_label
                ));
            }
        }
    }
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct SyncTimestampsFile {
    version: u32,
    #[serde(default, rename = "lastSyncUnixMs")]
    last_sync_unix_ms: BTreeMap<String, u64>,
}

fn sync_meta_path(home: &Path) -> PathBuf {
    ProfileStore::directory(home).join(".shared-state-sync.json")
}

fn read_sync_meta(home: &Path) -> SyncTimestampsFile {
    let path = sync_meta_path(home);
    let Ok(file) = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC)
        .open(&path)
    else {
        return SyncTimestampsFile {
            version: 1,
            last_sync_unix_ms: BTreeMap::new(),
        };
    };
    let Ok(meta) = file.metadata() else {
        return SyncTimestampsFile {
            version: 1,
            last_sync_unix_ms: BTreeMap::new(),
        };
    };
    if !meta.is_file() || meta.len() > MAX_SYNC_META_BYTES {
        return SyncTimestampsFile {
            version: 1,
            last_sync_unix_ms: BTreeMap::new(),
        };
    }
    let mut data = Vec::new();
    if file
        .take(MAX_SYNC_META_BYTES + 1)
        .read_to_end(&mut data)
        .is_err()
    {
        return SyncTimestampsFile {
            version: 1,
            last_sync_unix_ms: BTreeMap::new(),
        };
    }
    serde_json::from_slice::<SyncTimestampsFile>(&data)
        .ok()
        .filter(|m| m.version == 1)
        .unwrap_or(SyncTimestampsFile {
            version: 1,
            last_sync_unix_ms: BTreeMap::new(),
        })
}

fn read_last_sync_time(home: &Path, profile: &Profile) -> Option<SystemTime> {
    let meta = read_sync_meta(home);
    let key = claude_json_path(profile, home)
        .to_string_lossy()
        .into_owned();
    let ms = *meta.last_sync_unix_ms.get(&key)?;
    UNIX_EPOCH.checked_add(Duration::from_millis(ms))
}

fn record_sync_timestamps(home: &Path, profiles: &[Profile], now_override: Option<SystemTime>) {
    let now = now_override.unwrap_or_else(SystemTime::now);
    let now_ms = now
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64);
    let mut meta = read_sync_meta(home);
    meta.version = 1;
    for profile in profiles {
        if !is_sharable_claude_profile(profile) {
            continue;
        }
        let key = claude_json_path(profile, home)
            .to_string_lossy()
            .into_owned();
        meta.last_sync_unix_ms.insert(key, now_ms);
    }
    let dir = ProfileStore::directory(home);
    if ensure_private_directory(&dir).is_err() {
        return;
    }
    let path = sync_meta_path(home);
    let Ok(mut encoded) = serde_json::to_vec_pretty(&meta) else {
        return;
    };
    encoded.push(b'\n');
    let tmp = dir.join(format!(".shared-state-sync-{}.tmp", Uuid::new_v4()));
    let Ok(mut file) = OpenOptions::new()
        .create_new(true)
        .write(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(&tmp)
    else {
        return;
    };
    let ok = file.write_all(&encoded).is_ok()
        && file
            .set_permissions(fs::Permissions::from_mode(0o600))
            .is_ok()
        && file.sync_all().is_ok();
    drop(file);
    if ok {
        let _ = fs::rename(&tmp, &path);
    } else {
        let _ = fs::remove_file(&tmp);
    }
}

// ---------------------------------------------------------------------------
// Layer 3: Generic MCP OAuth Sync (`mcpOAuth` & `mcpOAuthClientConfig`)
// ---------------------------------------------------------------------------

/// Synchronizes generic MCP OAuth entries (`mcpOAuth` & `mcpOAuthClientConfig`) across all
/// readable Claude profiles without ever modifying `claudeAiOauth` or writing any new plaintext file.
pub fn sync_mcp_oauth_all(
    profiles: &[Profile],
    home: &Path,
    dry_run: bool,
    report: &mut SharedWorkspaceSyncReport,
) {
    let home_buf = home.to_path_buf();
    sync_mcp_oauth_with(
        profiles,
        None,
        dry_run,
        move |p| CredentialStore::read_stored(p, &home_buf),
        CredentialStore::write_stored,
        report,
    );
}

/// Synchronizes generic MCP OAuth entries into `target` from all readable Claude profiles.
pub fn sync_mcp_oauth_for_launch(
    target: &Profile,
    all_profiles: &[Profile],
    home: &Path,
    report: &mut SharedWorkspaceSyncReport,
) {
    let home_buf = home.to_path_buf();
    sync_mcp_oauth_with(
        all_profiles,
        Some(target),
        false,
        move |p| CredentialStore::read_stored(p, &home_buf),
        CredentialStore::write_stored,
        report,
    );
}

struct ReadableCredentialDoc {
    profile: Profile,
    source_rank: (SystemTime, usize),
    root: Map<String, Value>,
}

struct McpWinner {
    value: Value,
    expires_at: Option<f64>,
    has_access_token: bool,
    has_refresh_token: bool,
    source_rank: (SystemTime, usize),
    winner_profile_idx: usize,
}

struct ClientConfigWinner {
    value: Value,
    paired_with_mcp_winner: bool,
    source_rank: (SystemTime, usize),
}

struct MergedMcpOAuth {
    mcp_oauth: Map<String, Value>,
    client_config: Map<String, Value>,
}

impl MergedMcpOAuth {
    fn is_empty(&self) -> bool {
        self.mcp_oauth.is_empty() && self.client_config.is_empty()
    }
}

/// Injectable MCP OAuth synchronization boundary used by both production code and
/// isolated Keychain / file-store tests.
pub fn sync_mcp_oauth_with<R, W>(
    profiles: &[Profile],
    target_only: Option<&Profile>,
    dry_run: bool,
    read_fn: R,
    write_fn: W,
    report: &mut SharedWorkspaceSyncReport,
) where
    R: Fn(&Profile) -> Result<StoredCredentials, MonitorError>,
    W: Fn(&[u8], &StoredCredentials) -> Result<(), MonitorError>,
{
    let mut readable: Vec<ReadableCredentialDoc> = Vec::new();
    let mut seen_services = BTreeSet::new();

    for (idx, profile) in profiles.iter().enumerate() {
        if !is_sharable_claude_profile(profile) {
            continue;
        }
        let service = CredentialStore::service_name(profile);
        if !seen_services.insert(service) {
            continue;
        }
        match read_fn(profile) {
            Ok(stored) => match serde_json::from_slice::<Value>(&stored.data) {
                Ok(Value::Object(root)) => {
                    let mtime = credential_source_mtime(&stored.source, profile);
                    readable.push(ReadableCredentialDoc {
                        profile: profile.clone(),
                        source_rank: (mtime, idx),
                        root,
                    });
                }
                _ => {
                    report.warnings.push(format!(
                        "{}: skipped MCP OAuth sync (unrecognized credential document)",
                        profile.command
                    ));
                }
            },
            Err(MonitorError::NoCredentials) => {
                // Normal for profiles without a Claude OAuth login (e.g. API key, Vertex, unsigned-in).
            }
            Err(MonitorError::KeychainLocked) => {
                report.warnings.push(format!(
                    "{}: skipped MCP OAuth sync (Keychain unavailable or locked)",
                    profile.command
                ));
            }
            Err(err) => {
                report.warnings.push(format!(
                    "{}: skipped MCP OAuth sync ({err})",
                    profile.command
                ));
            }
        }
    }

    if readable.is_empty() {
        return;
    }

    let merged = merge_mcp_oauth_docs(&readable);
    if merged.is_empty() {
        return;
    }

    let mut server_names: BTreeSet<String> = report.mcp_oauth_servers.iter().cloned().collect();
    for key in merged.mcp_oauth.keys() {
        server_names.insert(key.clone());
    }
    report.mcp_oauth_servers = server_names.into_iter().collect();

    for doc in &readable {
        if let Some(target) = target_only
            && CredentialStore::service_name(&doc.profile) != CredentialStore::service_name(target)
        {
            continue;
        }

        if !needs_mcp_oauth_update(&doc.root, &merged) {
            continue;
        }

        if dry_run {
            report.mcp_oauth_updated += 1;
            continue;
        }

        let cfg_dir = Path::new(&doc.profile.config_directory);
        if !cfg_dir.is_dir() {
            report.warnings.push(format!(
                "{}: skipped MCP OAuth write (config directory missing)",
                doc.profile.command
            ));
            continue;
        }

        let write_lock_path = cfg_dir.join(".storage-write.lock");
        let mut write_lock = match ClaudeCredentialLock::acquire(
            std::slice::from_ref(&write_lock_path),
            Duration::from_secs(3),
            Duration::from_secs(15),
            Duration::from_secs(4),
        ) {
            Ok(lock) => lock,
            Err(_) => {
                report.warnings.push(format!(
                    "{}: skipped MCP OAuth write (.storage-write.lock busy)",
                    doc.profile.command
                ));
                continue;
            }
        };

        let write_outcome = (|| -> Result<bool, MonitorError> {
            write_lock.assert_owned()?;
            let latest = read_fn(&doc.profile)?;
            let mut latest_root: Map<String, Value> = match serde_json::from_slice(&latest.data) {
                Ok(Value::Object(map)) => map,
                _ => return Err(MonitorError::CredentialChanged),
            };
            // Never write if claudeAiOauth disappeared or changed into non-object.
            if !latest_root
                .get("claudeAiOauth")
                .is_some_and(Value::is_object)
            {
                return Err(MonitorError::CredentialChanged);
            }

            // Re-merge against `latest_root` so a fresher MCP token written by Claude Code right
            // before we took the lock is never downgraded.
            let latest_merged = merge_with_latest(&merged, &latest_root);
            if !needs_mcp_oauth_update(&latest_root, &latest_merged) {
                return Ok(false);
            }

            if !latest_merged.mcp_oauth.is_empty() {
                latest_root.insert(
                    "mcpOAuth".to_owned(),
                    Value::Object(latest_merged.mcp_oauth),
                );
            }
            if !latest_merged.client_config.is_empty() {
                latest_root.insert(
                    "mcpOAuthClientConfig".to_owned(),
                    Value::Object(latest_merged.client_config),
                );
            }

            let serialized = serde_json::to_string(&Value::Object(latest_root))?;
            let encoded = escape_json_ascii_utf16(&serialized);
            if encoded.len() > credential_write_limit(&latest.source) {
                return Err(MonitorError::CredentialWriteFailed);
            }

            write_fn(&encoded, &latest)?;
            write_lock.assert_owned()?;
            Ok(true)
        })();

        write_lock.release();

        match write_outcome {
            Ok(true) => {
                report.mcp_oauth_updated += 1;
            }
            Ok(false) => {}
            Err(err) => {
                report.warnings.push(format!(
                    "{}: could not update MCP OAuth credentials ({err})",
                    doc.profile.command
                ));
            }
        }
    }
}

fn credential_write_limit(source: &CredentialSource) -> usize {
    match source {
        #[cfg(target_os = "macos")]
        CredentialSource::Keychain { .. } => KEYCHAIN_WRITE_LIMIT,
        CredentialSource::PlaintextFile { .. } | CredentialSource::FileStore { .. } => {
            CREDENTIAL_SIZE_LIMIT
        }
    }
}

fn credential_source_mtime(source: &CredentialSource, profile: &Profile) -> SystemTime {
    match source {
        CredentialSource::PlaintextFile { path, .. } => fs::symlink_metadata(path)
            .ok()
            .and_then(|m| m.modified().ok())
            .unwrap_or(UNIX_EPOCH),
        CredentialSource::FileStore { path, .. } => {
            // Prefer per-profile `.claude.json` mtime when available, else store file mtime.
            let profile_cj = Path::new(&profile.config_directory).join(".claude.json");
            stat_claude_json_mtime(&profile_cj).unwrap_or_else(|| {
                fs::symlink_metadata(path)
                    .ok()
                    .and_then(|m| m.modified().ok())
                    .unwrap_or(UNIX_EPOCH)
            })
        }
        #[cfg(target_os = "macos")]
        CredentialSource::Keychain { .. } => {
            let profile_cj = Path::new(&profile.config_directory).join(".claude.json");
            stat_claude_json_mtime(&profile_cj).unwrap_or(UNIX_EPOCH)
        }
    }
}

fn mcp_entry_metrics(value: &Value) -> (Option<f64>, bool, bool) {
    let Some(obj) = value.as_object() else {
        return (None, false, false);
    };
    let expires_at = obj
        .get("expiresAt")
        .and_then(Value::as_f64)
        .filter(|v| v.is_finite() && *v > 0.0);
    let has_access = obj
        .get("accessToken")
        .and_then(Value::as_str)
        .is_some_and(|s| !s.is_empty());
    let has_refresh = obj
        .get("refreshToken")
        .and_then(Value::as_str)
        .is_some_and(|s| !s.is_empty());
    (expires_at, has_access, has_refresh)
}

fn candidate_beats_mcp_winner(
    cand_exp: Option<f64>,
    cand_access: bool,
    cand_refresh: bool,
    cand_rank: (SystemTime, usize),
    winner: &McpWinner,
) -> bool {
    match (cand_exp, winner.expires_at) {
        (Some(c), Some(w)) => {
            if c > w {
                return true;
            }
            if c < w {
                return false;
            }
        }
        (Some(_), None) => return true,
        (None, Some(_)) => return false,
        (None, None) => {}
    }
    if cand_access != winner.has_access_token {
        return cand_access;
    }
    if cand_refresh != winner.has_refresh_token {
        return cand_refresh;
    }
    cand_rank > winner.source_rank
}

fn merge_mcp_oauth_docs(docs: &[ReadableCredentialDoc]) -> MergedMcpOAuth {
    let mut winners: BTreeMap<String, McpWinner> = BTreeMap::new();

    for (idx, doc) in docs.iter().enumerate() {
        let Some(mcp_map) = doc.root.get("mcpOAuth").and_then(Value::as_object) else {
            continue;
        };
        for (server_key, entry) in mcp_map {
            let (expires_at, has_access_token, has_refresh_token) = mcp_entry_metrics(entry);
            let replace = match winners.get(server_key) {
                None => true,
                Some(existing) => candidate_beats_mcp_winner(
                    expires_at,
                    has_access_token,
                    has_refresh_token,
                    doc.source_rank,
                    existing,
                ),
            };
            if replace {
                winners.insert(
                    server_key.clone(),
                    McpWinner {
                        value: entry.clone(),
                        expires_at,
                        has_access_token,
                        has_refresh_token,
                        source_rank: doc.source_rank,
                        winner_profile_idx: idx,
                    },
                );
            }
        }
    }

    let mut client_winners: BTreeMap<String, ClientConfigWinner> = BTreeMap::new();
    for (idx, doc) in docs.iter().enumerate() {
        let Some(cfg_map) = doc
            .root
            .get("mcpOAuthClientConfig")
            .and_then(Value::as_object)
        else {
            continue;
        };
        for (cfg_key, entry) in cfg_map {
            let paired = winners
                .get(cfg_key)
                .is_some_and(|w| w.winner_profile_idx == idx);
            let replace = match client_winners.get(cfg_key) {
                None => true,
                Some(existing) => {
                    if paired != existing.paired_with_mcp_winner {
                        paired
                    } else {
                        doc.source_rank > existing.source_rank
                    }
                }
            };
            if replace {
                client_winners.insert(
                    cfg_key.clone(),
                    ClientConfigWinner {
                        value: entry.clone(),
                        paired_with_mcp_winner: paired,
                        source_rank: doc.source_rank,
                    },
                );
            }
        }
    }

    let mcp_oauth = winners.into_iter().map(|(k, w)| (k, w.value)).collect();
    let client_config = client_winners
        .into_iter()
        .map(|(k, w)| (k, w.value))
        .collect();

    MergedMcpOAuth {
        mcp_oauth,
        client_config,
    }
}

fn merge_with_latest(merged: &MergedMcpOAuth, latest: &Map<String, Value>) -> MergedMcpOAuth {
    let mut mcp_oauth = merged.mcp_oauth.clone();
    let mut latest_won_servers = BTreeSet::new();

    if let Some(latest_mcp) = latest.get("mcpOAuth").and_then(Value::as_object) {
        for (server_key, latest_entry) in latest_mcp {
            let (l_exp, l_acc, l_ref) = mcp_entry_metrics(latest_entry);
            let keep_latest = match mcp_oauth.get(server_key) {
                None => true,
                Some(m_entry) => {
                    let (m_exp, m_acc, m_ref) = mcp_entry_metrics(m_entry);
                    let w = McpWinner {
                        value: m_entry.clone(),
                        expires_at: m_exp,
                        has_access_token: m_acc,
                        has_refresh_token: m_ref,
                        source_rank: (UNIX_EPOCH, 0),
                        winner_profile_idx: 0,
                    };
                    // Latest wins ONLY if strictly better (higher expiresAt, or better token state).
                    match (l_exp, w.expires_at) {
                        (Some(l), Some(m)) if l > m => true,
                        (Some(l), Some(m)) if l < m => false,
                        (Some(_), None) => true,
                        (None, Some(_)) => false,
                        _ => {
                            (l_acc && !w.has_access_token)
                                || (l_acc == w.has_access_token && l_ref && !w.has_refresh_token)
                        }
                    }
                }
            };
            if keep_latest {
                mcp_oauth.insert(server_key.clone(), latest_entry.clone());
                latest_won_servers.insert(server_key.clone());
            }
        }
    }

    let mut client_config = merged.client_config.clone();
    if let Some(latest_cfg) = latest
        .get("mcpOAuthClientConfig")
        .and_then(Value::as_object)
    {
        for (cfg_key, cfg_val) in latest_cfg {
            if !client_config.contains_key(cfg_key) || latest_won_servers.contains(cfg_key) {
                client_config.insert(cfg_key.clone(), cfg_val.clone());
            }
        }
    }

    MergedMcpOAuth {
        mcp_oauth,
        client_config,
    }
}

fn needs_mcp_oauth_update(root: &Map<String, Value>, merged: &MergedMcpOAuth) -> bool {
    let mcp_differs = if merged.mcp_oauth.is_empty() {
        false
    } else {
        let cur = root
            .get("mcpOAuth")
            .cloned()
            .unwrap_or_else(|| Value::Object(Map::new()));
        canonical_json_value(&cur) != canonical_json_value(&Value::Object(merged.mcp_oauth.clone()))
    };
    let cfg_differs = if merged.client_config.is_empty() {
        false
    } else {
        let cur = root
            .get("mcpOAuthClientConfig")
            .cloned()
            .unwrap_or_else(|| Value::Object(Map::new()));
        canonical_json_value(&cur)
            != canonical_json_value(&Value::Object(merged.client_config.clone()))
    };
    mcp_differs || cfg_differs
}

fn canonical_json_value(value: &Value) -> Value {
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
                Value::Number(n.clone())
            }
        }
        Value::Array(items) => Value::Array(items.iter().map(canonical_json_value).collect()),
        Value::Object(map) => Value::Object(
            map.iter()
                .map(|(k, v)| (k.clone(), canonical_json_value(v)))
                .collect(),
        ),
        other => other.clone(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;
    use std::sync::{Arc, Mutex};

    fn set_file_mtime(path: &Path, secs: i64) {
        let path_c = CString::new(path.as_os_str().as_bytes()).unwrap();
        let times = [
            libc::timeval {
                tv_sec: secs,
                tv_usec: 0,
            },
            libc::timeval {
                tv_sec: secs,
                tv_usec: 0,
            },
        ];
        assert_eq!(unsafe { libc::utimes(path_c.as_ptr(), times.as_ptr()) }, 0);
    }

    #[test]
    fn claude_json_sync_merges_shared_keys_and_isolates_auth_and_telemetry() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path();
        fs::set_permissions(home, fs::Permissions::from_mode(0o700)).unwrap();

        let default_dir = home.join(".claude");
        let managed_dir = home.join("managed");
        let imported_dir = home.join("imported");
        for d in [&default_dir, &managed_dir, &imported_dir] {
            fs::create_dir_all(d).unwrap();
            fs::set_permissions(d, fs::Permissions::from_mode(0o700)).unwrap();
        }

        let p_default = Profile::new("claude", default_dir.to_string_lossy());
        let p_managed = Profile::new("claude-work", managed_dir.to_string_lossy());
        let p_imported = Profile::new("claude-alt", imported_dir.to_string_lossy());

        let def_json = home.join(".claude.json");
        let mgr_json = managed_dir.join(".claude.json");
        let imp_json = imported_dir.join(".claude.json");

        fs::write(
            &def_json,
            serde_json::to_vec_pretty(&json!({
                "oauthAccount": {
                    "emailAddress": "alpha@fixture.test",
                    "accountUuid": "11111111-1111-4111-8111-111111111111",
                    "organizationUuid": "aaaa1111-1111-4111-8111-111111111111"
                },
                "userID": "user-alpha",
                "cachedFeatureFlags": {"flagA": true},
                "theme": "light",
                "hasCompletedOnboarding": true,
                "mcpServers": {
                    "shared-srv": {"command": "npx", "args": ["old"]},
                    "default-only": {"command": "node", "args": ["def.js"]}
                },
                "projects": {
                    "/repo/app": {
                        "mcpServers": {"proj-a": {"command": "tool-a"}},
                        "allowedTools": ["Read", "Edit"],
                        "disabledMcpjsonServers": ["noisy-a"],
                        "hasTrustDialogAccepted": true,
                        "lastCost": 1.25,
                        "lastSessionId": "sess-alpha",
                        "activeWorktreeSession": {"path": "/wt-a"}
                    }
                },
                "githubRepoPaths": {"org/app": ["/repo/app"]},
                "claudeAiMcpEverConnected": ["mcp-a"]
            }))
            .unwrap(),
        )
        .unwrap();
        set_file_mtime(&def_json, 1_700_000_100);

        fs::write(
            &mgr_json,
            serde_json::to_vec_pretty(&json!({
                "oauthAccount": {
                    "emailAddress": "beta@fixture.test",
                    "accountUuid": "22222222-2222-4222-8222-222222222222",
                    "organizationUuid": "bbbb2222-2222-4222-8222-222222222222"
                },
                "primaryApiKey": "legacy-key-beta",
                "customApiKeyResponses": {"approved": ["beta-key"]},
                "userID": "user-beta",
                "theme": "dark",
                "mcpServers": {
                    "shared-srv": {"command": "npx", "args": ["new"]},
                    "managed-only": {"command": "python3", "args": ["srv.py"]}
                },
                "projects": {
                    "/repo/app": {
                        "mcpServers": {"proj-b": {"command": "tool-b"}},
                        "allowedTools": ["Edit", "Bash"],
                        "disabledMcpjsonServers": ["noisy-b"],
                        "hasTrustDialogAccepted": false,
                        "lastCost": 9.50,
                        "lastSessionId": "sess-beta"
                    }
                },
                "githubRepoPaths": {"org/app": ["/repo/app", "/repo/app-2"], "org/lib": ["/repo/lib"]},
                "claudeAiMcpEverConnected": ["mcp-b"]
            }))
            .unwrap(),
        )
        .unwrap();
        set_file_mtime(&mgr_json, 1_700_000_300);

        fs::write(
            &imp_json,
            serde_json::to_vec_pretty(&json!({
                "oauthAccount": {
                    "emailAddress": "gamma@fixture.test",
                    "accountUuid": "33333333-3333-4333-8333-333333333333",
                    "organizationUuid": "cccc3333-3333-4333-8333-333333333333"
                },
                "userID": "user-gamma",
                "editorMode": "vim"
            }))
            .unwrap(),
        )
        .unwrap();
        set_file_mtime(&imp_json, 1_700_000_200);

        let profiles = vec![p_default, p_managed, p_imported];

        // Dry run reports all 3 updates without modifying any file.
        let before_def = fs::read(&def_json).unwrap();
        let before_mgr = fs::read(&mgr_json).unwrap();
        let before_imp = fs::read(&imp_json).unwrap();
        let mut dry_report = SharedWorkspaceSyncReport {
            dry_run: true,
            ..Default::default()
        };
        sync_claude_json_all(&profiles, home, true, &mut dry_report);
        assert_eq!(dry_report.claude_json_updated, 3);
        assert_eq!(fs::read(&def_json).unwrap(), before_def);
        assert_eq!(fs::read(&mgr_json).unwrap(), before_mgr);
        assert_eq!(fs::read(&imp_json).unwrap(), before_imp);

        // Live sync updates all 3 files atomically with 0600 permissions.
        let mut report = SharedWorkspaceSyncReport::default();
        sync_claude_json_all(&profiles, home, false, &mut report);
        assert_eq!(report.claude_json_updated, 3);
        assert!(report.warnings.is_empty());

        for path in [&def_json, &mgr_json, &imp_json] {
            let mode = fs::symlink_metadata(path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
            let parsed: Value = serde_json::from_slice(&fs::read(path).unwrap()).unwrap();
            assert_eq!(parsed["theme"], "dark");
            assert_eq!(parsed["editorMode"], "vim");
            assert_eq!(parsed["hasCompletedOnboarding"], true);
            assert_eq!(parsed["mcpServers"]["shared-srv"]["args"], json!(["new"]));
            assert_eq!(parsed["mcpServers"]["default-only"]["command"], "node");
            assert_eq!(parsed["mcpServers"]["managed-only"]["command"], "python3");
            assert_eq!(
                parsed["projects"]["/repo/app"]["mcpServers"]["proj-a"]["command"],
                "tool-a"
            );
            assert_eq!(
                parsed["projects"]["/repo/app"]["mcpServers"]["proj-b"]["command"],
                "tool-b"
            );
            assert_eq!(
                parsed["projects"]["/repo/app"]["allowedTools"],
                json!(["Read", "Edit", "Bash"])
            );
            assert_eq!(
                parsed["projects"]["/repo/app"]["disabledMcpjsonServers"],
                json!(["noisy-a", "noisy-b"])
            );
            assert_eq!(
                parsed["projects"]["/repo/app"]["hasTrustDialogAccepted"],
                true
            );
            assert_eq!(
                parsed["githubRepoPaths"]["org/app"],
                json!(["/repo/app", "/repo/app-2"])
            );
            assert_eq!(parsed["githubRepoPaths"]["org/lib"], json!(["/repo/lib"]));
            assert_eq!(
                parsed["claudeAiMcpEverConnected"],
                json!(["mcp-a", "mcp-b"])
            );
        }

        // Verify per-profile isolated auth, API key, userID, flags, and telemetry stayed 100% intact.
        let def_after: Value = serde_json::from_slice(&fs::read(&def_json).unwrap()).unwrap();
        assert_eq!(
            def_after["oauthAccount"]["emailAddress"],
            "alpha@fixture.test"
        );
        assert_eq!(def_after["userID"], "user-alpha");
        assert_eq!(def_after["cachedFeatureFlags"]["flagA"], true);
        assert!(def_after.get("primaryApiKey").is_none());
        assert_eq!(def_after["projects"]["/repo/app"]["lastCost"], 1.25);
        assert_eq!(
            def_after["projects"]["/repo/app"]["lastSessionId"],
            "sess-alpha"
        );
        assert_eq!(
            def_after["projects"]["/repo/app"]["activeWorktreeSession"]["path"],
            "/wt-a"
        );

        let mgr_after: Value = serde_json::from_slice(&fs::read(&mgr_json).unwrap()).unwrap();
        assert_eq!(
            mgr_after["oauthAccount"]["emailAddress"],
            "beta@fixture.test"
        );
        assert_eq!(mgr_after["primaryApiKey"], "legacy-key-beta");
        assert_eq!(
            mgr_after["customApiKeyResponses"]["approved"],
            json!(["beta-key"])
        );
        assert_eq!(mgr_after["userID"], "user-beta");
        assert!(mgr_after.get("cachedFeatureFlags").is_none());
        assert_eq!(mgr_after["projects"]["/repo/app"]["lastCost"], 9.50);
        assert_eq!(
            mgr_after["projects"]["/repo/app"]["lastSessionId"],
            "sess-beta"
        );
        assert!(
            mgr_after["projects"]["/repo/app"]
                .get("activeWorktreeSession")
                .is_none()
        );

        let imp_after: Value = serde_json::from_slice(&fs::read(&imp_json).unwrap()).unwrap();
        assert_eq!(
            imp_after["oauthAccount"]["emailAddress"],
            "gamma@fixture.test"
        );
        assert_eq!(imp_after["userID"], "user-gamma");
        assert!(imp_after.get("primaryApiKey").is_none());
        assert!(imp_after["projects"]["/repo/app"].get("lastCost").is_none());
        assert!(
            imp_after["projects"]["/repo/app"]
                .get("lastSessionId")
                .is_none()
        );

        // Second sync is idempotent (0 writes).
        let mut second = SharedWorkspaceSyncReport::default();
        sync_claude_json_all(&profiles, home, false, &mut second);
        assert_eq!(second.claude_json_updated, 0);
    }

    #[test]
    fn mcp_oauth_sync_merges_highest_expiry_and_preserves_claude_ai_oauth() {
        let dir = tempfile::tempdir().unwrap();
        let dir_a = dir.path().join("acct-a");
        let dir_b = dir.path().join("acct-b");
        fs::create_dir_all(&dir_a).unwrap();
        fs::create_dir_all(&dir_b).unwrap();
        fs::set_permissions(&dir_a, fs::Permissions::from_mode(0o700)).unwrap();
        fs::set_permissions(&dir_b, fs::Permissions::from_mode(0o700)).unwrap();

        let prof_a = Profile::new("claude-alpha", dir_a.to_string_lossy());
        let prof_b = Profile::new("claude-beta", dir_b.to_string_lossy());
        let svc_a = CredentialStore::service_name(&prof_a);
        let svc_b = CredentialStore::service_name(&prof_b);

        let seed_a = serde_json::to_vec(&json!({
            "claudeAiOauth": {
                "accessToken": "fixture-claude-token-A",
                "refreshToken": "fixture-claude-refresh-A",
                "expiresAt": 1_800_000_000_000i64,
                "scopes": ["user:profile"]
            },
            "mcpOAuth": {
                "srv1": {"accessToken": "mcp-1", "expiresAt": 2000, "note": "採樣🌿"},
                "srv2": {"accessToken": "mcp-2-old", "expiresAt": 1000}
            },
            "mcpOAuthClientConfig": {
                "srv1": {"clientId": "cid-1"},
                "srv2": {"clientId": "cid-2-old"}
            },
            "unrelatedKeep": "alpha-keep"
        }))
        .unwrap();
        let seed_b = serde_json::to_vec(&json!({
            "claudeAiOauth": {
                "accessToken": "fixture-claude-token-B",
                "refreshToken": "fixture-claude-refresh-B",
                "expiresAt": 1_800_000_000_000i64,
                "scopes": ["user:profile"]
            },
            "mcpOAuth": {
                "srv2": {"accessToken": "mcp-2-new", "expiresAt": 5000},
                "srv3": {"accessToken": "mcp-3", "expiresAt": 3000}
            },
            "mcpOAuthClientConfig": {
                "srv2": {"clientId": "cid-2-new"},
                "srv3": {"clientId": "cid-3"}
            },
            "unrelatedKeep": "beta-keep"
        }))
        .unwrap();

        let store = Arc::new(Mutex::new(BTreeMap::from([
            (svc_a.clone(), seed_a),
            (svc_b.clone(), seed_b),
        ])));

        let store_r = Arc::clone(&store);
        let store_w = Arc::clone(&store);
        let read_fn = move |p: &Profile| -> Result<StoredCredentials, MonitorError> {
            let svc = CredentialStore::service_name(p);
            let data = store_r
                .lock()
                .unwrap()
                .get(&svc)
                .cloned()
                .ok_or(MonitorError::NoCredentials)?;
            Ok(StoredCredentials {
                profile: p.clone(),
                data,
                source: CredentialSource::PlaintextFile {
                    path: PathBuf::from(&p.config_directory).join(".credentials.json"),
                    device: 1,
                    inode: 1,
                },
            })
        };
        let write_fn =
            move |data: &[u8], replacing: &StoredCredentials| -> Result<(), MonitorError> {
                // Confirm ASCII-only escaping just like OAuthRefresh.
                assert!(data.iter().all(|&b| (0x20..=0x7E).contains(&b)));
                let svc = CredentialStore::service_name(&replacing.profile);
                store_w.lock().unwrap().insert(svc, data.to_vec());
                Ok(())
            };

        let profiles = vec![prof_a, prof_b];
        let mut report = SharedWorkspaceSyncReport::default();
        sync_mcp_oauth_with(&profiles, None, false, &read_fn, &write_fn, &mut report);

        assert_eq!(report.mcp_oauth_updated, 2);
        assert_eq!(report.mcp_oauth_servers, vec!["srv1", "srv2", "srv3"]);
        assert!(report.warnings.is_empty());

        let final_a_bytes = store.lock().unwrap().get(&svc_a).unwrap().clone();
        let final_b_bytes = store.lock().unwrap().get(&svc_b).unwrap().clone();
        let final_a_text = std::str::from_utf8(&final_a_bytes).unwrap();
        assert!(final_a_text.contains(r"\u63a1\u6a23\ud83c\udf3f"));

        let final_a: Value = serde_json::from_slice(&final_a_bytes).unwrap();
        let final_b: Value = serde_json::from_slice(&final_b_bytes).unwrap();

        // claudeAiOauth and unrelated keys MUST remain strictly per-profile!
        assert_eq!(
            final_a["claudeAiOauth"]["accessToken"],
            "fixture-claude-token-A"
        );
        assert_eq!(
            final_a["claudeAiOauth"]["refreshToken"],
            "fixture-claude-refresh-A"
        );
        assert_eq!(final_a["unrelatedKeep"], "alpha-keep");

        assert_eq!(
            final_b["claudeAiOauth"]["accessToken"],
            "fixture-claude-token-B"
        );
        assert_eq!(
            final_b["claudeAiOauth"]["refreshToken"],
            "fixture-claude-refresh-B"
        );
        assert_eq!(final_b["unrelatedKeep"], "beta-keep");

        // Both profiles share identical merged mcpOAuth & mcpOAuthClientConfig!
        for doc in [&final_a, &final_b] {
            assert_eq!(doc["mcpOAuth"]["srv1"]["expiresAt"], 2000);
            assert_eq!(doc["mcpOAuth"]["srv1"]["note"], "採樣🌿");
            assert_eq!(doc["mcpOAuth"]["srv2"]["accessToken"], "mcp-2-new");
            assert_eq!(doc["mcpOAuth"]["srv2"]["expiresAt"], 5000);
            assert_eq!(doc["mcpOAuth"]["srv3"]["expiresAt"], 3000);
            assert_eq!(doc["mcpOAuthClientConfig"]["srv1"]["clientId"], "cid-1");
            assert_eq!(doc["mcpOAuthClientConfig"]["srv2"]["clientId"], "cid-2-new");
            assert_eq!(doc["mcpOAuthClientConfig"]["srv3"]["clientId"], "cid-3");
        }

        // Second sync is idempotent (0 updates).
        let mut second = SharedWorkspaceSyncReport::default();
        sync_mcp_oauth_with(&profiles, None, false, &read_fn, &write_fn, &mut second);
        assert_eq!(second.mcp_oauth_updated, 0);
    }
}
