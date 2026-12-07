use super::ManagementError;
use super::shared_state::{
    SharedStateLock, SharedWorkspaceSyncOptions, SharedWorkspaceSyncReport,
    is_sharable_claude_profile, sync_claude_json_all, sync_claude_json_for_launch,
    sync_mcp_oauth_all, sync_mcp_oauth_for_launch,
};
use super::{Profile, ProfileStore, valid_path};
use crate::MonitorError;
use crate::secrets::is_control_or_format;
use chrono::Utc;
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::ffi::CString;
use std::fs::{self, File, OpenOptions};
use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::os::unix::io::RawFd;
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;
use uuid::Uuid;

/// Canonical directories always ensured (`0700`) in `~/.claude` and symlinked into every Claude
/// profile's config directory.
pub const CANONICAL_DIRECTORIES: &[&str] = &[
    "projects",
    "sessions",
    "session-env",
    "plans",
    "tasks",
    "teams",
    "plugins",
    "skills",
    "agents",
    "commands",
    "hooks",
    "memory",
    "rules",
    "output-styles",
    "file-history",
    "paste-cache",
    "shell-snapshots",
    "ide",
    "cache",
    "state",
    "debug",
    "downloads",
    "backups",
    "hud",
    "jobs",
    "security",
];
pub const REQUIRED_DIRECTORIES: &[&str] = CANONICAL_DIRECTORIES;
pub const CANONICAL_FILES: &[&str] = &["history.jsonl", "settings.json"];

/// Returns `true` for per-profile entries that MUST NEVER be symlinked to `~/.claude` or moved
/// out of a profile's private config directory (Claude Code login credentials, per-profile
/// `.claude.json` handled by Layer 2 JSON merge, lock files, org-scoped policy/remote settings,
/// daemon auth tokens, and temporary internal files).
pub fn is_excluded_from_workspace_sharing(name: &str) -> bool {
    if name.is_empty() || name == "." || name == ".." || name.contains('/') || name.contains('\0') {
        return true;
    }
    name == ".credentials.json"
        || name.starts_with(".credentials.json.")
        || name.starts_with(".claudock-credentials-")
        || name.starts_with(".claudock-refresh-")
        || name.starts_with(".claudock-rollback-")
        || name.starts_with(".claudock-shared-init-")
        || name.starts_with(".claudock-sync-tmp-")
        || name.starts_with(".claudock-link-")
        || name.starts_with(".claudock-history-")
        || name.starts_with(".claudock-move-")
        || name == ".claude.json"
        || name.starts_with(".claude.json.")
        || name.ends_with(".lock")
        || name == "policy-limits.json"
        || name.starts_with("policy-limits.json.")
        || name == "remote-settings.json"
        || name.starts_with("remote-settings.json.")
        || name.starts_with("daemon-auth-")
        || name == ".DS_Store"
}

const MAX_SETTINGS_BYTES: usize = 1_048_576;

const PROVIDER_FLAGS: &[&str] = &[
    "CLAUDE_CODE_USE_VERTEX",
    "CLAUDE_CODE_USE_BEDROCK",
    "CLAUDE_CODE_USE_FOUNDRY",
    "CLAUDE_CODE_USE_ANTHROPIC_AWS",
    "CLAUDE_CODE_USE_ANTHROPIC_GOOGLE_CLOUD",
    "CLAUDE_CODE_USE_MANTLE",
];

const CREDENTIAL_OVERRIDES: &[&str] = &[
    "ANTHROPIC_API_KEY",
    "ANTHROPIC_AUTH_TOKEN",
    "ANTHROPIC_CUSTOM_HEADERS",
    "CLAUDE_CONFIG_DIR",
    "CLAUDE_SECURESTORAGE_CONFIG_DIR",
    "CLAUDE_CODE_OAUTH_TOKEN",
    "CLAUDE_CODE_OAUTH_REFRESH_TOKEN",
    "CLAUDE_CODE_OAUTH_CLIENT_ID",
    "CLAUDE_CODE_OAUTH_SCOPES",
    "ANTHROPIC_PROFILE",
    "ANTHROPIC_FEDERATION_RULE_ID",
    "ANTHROPIC_IDENTITY_TOKEN_FILE",
    "ANTHROPIC_ORGANIZATION_ID",
    "CLAUDE_CODE_API_KEY_FILE_DESCRIPTOR",
    "CLAUDE_CODE_OAUTH_TOKEN_FILE_DESCRIPTOR",
    "CLAUDE_CODE_GATEWAY_TOKEN_FILE_DESCRIPTOR",
    "CLAUDE_CODE_WEBSOCKET_AUTH_FILE_DESCRIPTOR",
    "CLAUDE_CODE_PROVIDER_MANAGED_BY_HOST",
    "CLAUDE_BG_AUTH_SNAPSHOT_PATH",
    "CLAUDE_CODE_SDK_HAS_HOST_AUTH_REFRESH",
    "CLAUDE_CODE_SDK_HAS_OAUTH_REFRESH",
    "ANTHROPIC_UNIX_SOCKET",
];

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
// SubscriptionConfiguration (`Sources/UsageCore/SubscriptionConfiguration.swift`)
// ---------------------------------------------------------------------------

pub struct SubscriptionConfiguration;

impl SubscriptionConfiguration {
    fn unsupported() -> MonitorError {
        MonitorError::Unsupported(
            "Claudock supports a Claude Pro, Max, Team, or Enterprise subscription, or a Console API key stored by Claudock. Use readable JSON settings without external providers, authentication/storage overrides, or apiKeyHelper."
                .to_owned(),
        )
    }

    pub fn validate(config_directory: &str) -> Result<(), MonitorError> {
        if !config_directory.starts_with('/') || config_directory.chars().any(is_control_or_format)
        {
            return Err(Self::unsupported());
        }
        let dir_c = CString::new(config_directory.as_bytes()).map_err(|_| Self::unsupported())?;
        let mut st: libc::stat = unsafe { std::mem::zeroed() };
        if unsafe { libc::stat(dir_c.as_ptr(), &mut st) } == 0 {
            if (st.st_mode & libc::S_IFMT) != libc::S_IFDIR {
                return Err(Self::unsupported());
            }
        } else {
            let err = std::io::Error::last_os_error().raw_os_error().unwrap_or(0);
            if err != libc::ENOENT {
                return Err(Self::unsupported());
            }
            let mut linfo: libc::stat = unsafe { std::mem::zeroed() };
            if unsafe { libc::lstat(dir_c.as_ptr(), &mut linfo) } == 0
                || std::io::Error::last_os_error().raw_os_error() != Some(libc::ENOENT)
            {
                return Err(Self::unsupported());
            }
        }

        for name in ["settings.json", "settings.local.json"] {
            let path = Path::new(config_directory).join(name);
            let Some(data) = read_settings_file(&path)? else {
                continue;
            };
            let root: Value = serde_json::from_slice(&data).map_err(|_| Self::unsupported())?;
            let obj = root.as_object().ok_or_else(Self::unsupported)?;
            if let Some(helper) = obj.get("apiKeyHelper")
                && helper.as_str() != Some("")
            {
                return Err(Self::unsupported());
            }
            if let Some(env_val) = obj.get("env") {
                let env_obj = env_val.as_object().ok_or_else(Self::unsupported)?;
                for flag in PROVIDER_FLAGS {
                    if let Some(val) = env_obj.get(*flag)
                        && is_provider_enabled(val)?
                    {
                        return Err(Self::unsupported());
                    }
                }
                for key in CREDENTIAL_OVERRIDES {
                    if let Some(val) = env_obj.get(*key)
                        && val.as_str() != Some("")
                    {
                        return Err(Self::unsupported());
                    }
                }
                if let Some(val) = env_obj.get("ANTHROPIC_BASE_URL") {
                    let text = val.as_str().ok_or_else(Self::unsupported)?;
                    if !text.is_empty() {
                        let parsed = reqwest::Url::parse(text).map_err(|_| Self::unsupported())?;
                        if !parsed.scheme().eq_ignore_ascii_case("https")
                            || !parsed
                                .host_str()
                                .is_some_and(|h| h.eq_ignore_ascii_case("api.anthropic.com"))
                            || !matches!(parsed.port(), None | Some(443))
                            || (!parsed.path().is_empty() && parsed.path() != "/")
                            || !parsed.username().is_empty()
                            || parsed.password().is_some()
                            || parsed.query().is_some()
                            || parsed.fragment().is_some()
                        {
                            return Err(Self::unsupported());
                        }
                    }
                }
            }
        }
        Ok(())
    }
}

fn is_provider_enabled(val: &Value) -> Result<bool, MonitorError> {
    if let Some(text) = val.as_str() {
        return match text.trim().to_ascii_lowercase().as_str() {
            "1" | "true" => Ok(true),
            "" | "0" | "false" => Ok(false),
            _ => Err(SubscriptionConfiguration::unsupported()),
        };
    }
    if let Some(b) = val.as_bool() {
        return Ok(b);
    }
    if let Some(n) = val.as_f64() {
        if n == 1.0 {
            return Ok(true);
        }
        if n == 0.0 {
            return Ok(false);
        }
    }
    Err(SubscriptionConfiguration::unsupported())
}

fn read_settings_file(path: &Path) -> Result<Option<Vec<u8>>, MonitorError> {
    let path_c = CString::new(path.as_os_str().as_bytes())
        .map_err(|_| SubscriptionConfiguration::unsupported())?;
    let mut entry: libc::stat = unsafe { std::mem::zeroed() };
    if unsafe { libc::lstat(path_c.as_ptr(), &mut entry) } != 0 {
        if std::io::Error::last_os_error().raw_os_error() == Some(libc::ENOENT) {
            return Ok(None);
        }
        return Err(SubscriptionConfiguration::unsupported());
    }
    let fd = unsafe {
        libc::open(
            path_c.as_ptr(),
            libc::O_RDONLY | libc::O_NONBLOCK | libc::O_CLOEXEC,
        )
    };
    if fd < 0 {
        return Err(SubscriptionConfiguration::unsupported());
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
        || before.st_size < 0
        || before.st_size as usize > MAX_SETTINGS_BYTES
    {
        return Err(SubscriptionConfiguration::unsupported());
    }
    let mut data = Vec::with_capacity(before.st_size as usize);
    let mut buf = [0u8; 16_384];
    loop {
        let remaining = MAX_SETTINGS_BYTES + 1 - data.len();
        if remaining == 0 {
            return Err(SubscriptionConfiguration::unsupported());
        }
        let to_read = buf.len().min(remaining);
        let n = unsafe { libc::read(fd, buf.as_mut_ptr().cast(), to_read) };
        if n < 0 {
            if std::io::Error::last_os_error().raw_os_error() == Some(libc::EINTR) {
                continue;
            }
            return Err(SubscriptionConfiguration::unsupported());
        }
        if n == 0 {
            break;
        }
        data.extend_from_slice(&buf[..n as usize]);
        if data.len() > MAX_SETTINGS_BYTES {
            return Err(SubscriptionConfiguration::unsupported());
        }
    }
    let mut after: libc::stat = unsafe { std::mem::zeroed() };
    let mut current: libc::stat = unsafe { std::mem::zeroed() };
    if unsafe { libc::fstat(fd, &mut after) } != 0
        || unsafe { libc::stat(path_c.as_ptr(), &mut current) } != 0
        || (current.st_mode & libc::S_IFMT) != libc::S_IFREG
        || after.st_dev != before.st_dev
        || after.st_ino != before.st_ino
        || after.st_size != before.st_size
        || data.len() != before.st_size as usize
        || after.st_mtime != before.st_mtime
        || after.st_mtime_nsec != before.st_mtime_nsec
        || current.st_dev != before.st_dev
        || current.st_ino != before.st_ino
        || current.st_size != before.st_size
        || current.st_mtime != before.st_mtime
        || current.st_mtime_nsec != before.st_mtime_nsec
    {
        return Err(SubscriptionConfiguration::unsupported());
    }
    Ok(Some(data))
}

// ---------------------------------------------------------------------------
// SharedProfileWorkspace (`Sources/UsageCore/SharedProfileWorkspace.swift`)
// ---------------------------------------------------------------------------

enum OwnedKind {
    Directory,
    File(Vec<u8>),
    Link,
}

struct OwnedEntry {
    parent: RawFd,
    name: CString,
    original: libc::stat,
    kind: OwnedKind,
}

impl OwnedEntry {
    fn still_owned(&self) -> bool {
        let mut info: libc::stat = unsafe { std::mem::zeroed() };
        let rc = unsafe {
            libc::fstatat(
                self.parent,
                self.name.as_ptr(),
                &mut info,
                libc::AT_SYMLINK_NOFOLLOW,
            )
        };
        rc == 0 && same_identity(&info, &self.original)
    }

    fn removable(&self, info: &libc::stat, name: &CString) -> bool {
        if !same_identity(info, &self.original)
            || info.st_uid != self.original.st_uid
            || info.st_mode != self.original.st_mode
        {
            return false;
        }
        if let OwnedKind::File(expected) = &self.kind {
            if info.st_size as usize != expected.len()
                || info.st_nlink != 1
                || info.st_mtime != self.original.st_mtime
                || info.st_mtime_nsec != self.original.st_mtime_nsec
            {
                return false;
            }
            let fd = unsafe {
                libc::openat(
                    self.parent,
                    name.as_ptr(),
                    libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC,
                )
            };
            if fd < 0 {
                return false;
            }
            struct CloseFd(RawFd);
            impl Drop for CloseFd {
                fn drop(&mut self) {
                    unsafe {
                        libc::close(self.0);
                    }
                }
            }
            let _close = CloseFd(fd);
            let mut opened: libc::stat = unsafe { std::mem::zeroed() };
            if unsafe { libc::fstat(fd, &mut opened) } != 0
                || !same_identity(&opened, &self.original)
            {
                return false;
            }
            let mut buf = vec![0u8; expected.len() + 1];
            let mut read_total = 0usize;
            loop {
                let n = unsafe {
                    libc::read(
                        fd,
                        buf.as_mut_ptr().add(read_total).cast(),
                        buf.len() - read_total,
                    )
                };
                if n < 0 {
                    if std::io::Error::last_os_error().raw_os_error() == Some(libc::EINTR) {
                        continue;
                    }
                    return false;
                }
                if n == 0 {
                    break;
                }
                read_total += n as usize;
                if read_total > expected.len() {
                    return false;
                }
            }
            return &buf[..read_total] == expected.as_slice();
        }
        true
    }

    fn remove_if_unchanged(&self) {
        let mut info: libc::stat = unsafe { std::mem::zeroed() };
        if unsafe {
            libc::fstatat(
                self.parent,
                self.name.as_ptr(),
                &mut info,
                libc::AT_SYMLINK_NOFOLLOW,
            )
        } != 0
            || !self.removable(&info, &self.name)
        {
            return;
        }
        let quarantine_str = format!(".claudock-rollback-{}", Uuid::new_v4());
        let Ok(quarantine) = CString::new(quarantine_str) else {
            return;
        };
        if rename_exclusive(self.parent, &self.name, &quarantine).is_err() {
            return;
        }
        let mut moved: libc::stat = unsafe { std::mem::zeroed() };
        if unsafe {
            libc::fstatat(
                self.parent,
                quarantine.as_ptr(),
                &mut moved,
                libc::AT_SYMLINK_NOFOLLOW,
            )
        } != 0
            || !self.removable(&moved, &quarantine)
        {
            let _ = rename_exclusive(self.parent, &quarantine, &self.name);
            return;
        }
        let flags = match self.kind {
            OwnedKind::Directory => libc::AT_REMOVEDIR,
            OwnedKind::File(_) | OwnedKind::Link => 0,
        };
        if unsafe { libc::unlinkat(self.parent, quarantine.as_ptr(), flags) } != 0 {
            // Non-empty directory or concurrent change: restore rather than recursively delete.
            let _ = rename_exclusive(self.parent, &quarantine, &self.name);
        }
    }
}

pub struct PreparedWorkspace {
    entries: Vec<OwnedEntry>,
    retained_parents: BTreeMap<RawFd, RawFd>,
    account_directory: Option<PathBuf>,
    account_identity: Option<libc::stat>,
    source_directory: Option<PathBuf>,
    source_identity: Option<libc::stat>,
    codex: bool,
}

impl PreparedWorkspace {
    fn new(codex: bool) -> Self {
        Self {
            entries: Vec::new(),
            retained_parents: BTreeMap::new(),
            account_directory: None,
            account_identity: None,
            source_directory: None,
            source_identity: None,
            codex,
        }
    }

    fn record(
        &mut self,
        parent: RawFd,
        name: &str,
        kind: OwnedKind,
    ) -> Result<(), ManagementError> {
        let name_c = CString::new(name).map_err(|_| ManagementError::IoFailure)?;
        let mut info: libc::stat = unsafe { std::mem::zeroed() };
        if unsafe {
            libc::fstatat(
                parent,
                name_c.as_ptr(),
                &mut info,
                libc::AT_SYMLINK_NOFOLLOW,
            )
        } != 0
        {
            return Err(ManagementError::IoFailure);
        }
        let retained = if let Some(&existing) = self.retained_parents.get(&parent) {
            existing
        } else {
            let duped = unsafe { libc::dup(parent) };
            if duped < 0 {
                return Err(ManagementError::IoFailure);
            }
            unsafe {
                libc::fcntl(duped, libc::F_SETFD, libc::FD_CLOEXEC);
            }
            self.retained_parents.insert(parent, duped);
            duped
        };
        self.entries.push(OwnedEntry {
            parent: retained,
            name: name_c,
            original: info,
            kind,
        });
        Ok(())
    }

    pub fn validate(&self) -> Result<(), ManagementError> {
        let account_dir = self
            .account_directory
            .as_ref()
            .ok_or(ManagementError::IoFailure)?;
        let account_id = self
            .account_identity
            .as_ref()
            .ok_or(ManagementError::IoFailure)?;

        let mut current: libc::stat = unsafe { std::mem::zeroed() };
        let acct_c = CString::new(account_dir.as_os_str().as_bytes())
            .map_err(|_| ManagementError::IoFailure)?;
        if unsafe { libc::stat(acct_c.as_ptr(), &mut current) } != 0
            || !same_identity(&current, account_id)
        {
            return Err(ManagementError::ConcurrentChange);
        }

        if !self.codex {
            let source_dir = self
                .source_directory
                .as_ref()
                .ok_or(ManagementError::IoFailure)?;
            let source_id = self
                .source_identity
                .as_ref()
                .ok_or(ManagementError::IoFailure)?;
            let src_c = CString::new(source_dir.as_os_str().as_bytes())
                .map_err(|_| ManagementError::IoFailure)?;
            if unsafe { libc::stat(src_c.as_ptr(), &mut current) } != 0
                || !same_identity(&current, source_id)
            {
                return Err(ManagementError::ConcurrentChange);
            }
            for name in CANONICAL_DIRECTORIES.iter().chain(CANONICAL_FILES.iter()) {
                let link_path = account_dir.join(name);
                let expected_target = source_dir.join(name);
                let Ok(actual_target) = fs::read_link(&link_path) else {
                    return Err(ManagementError::ConcurrentChange);
                };
                if actual_target != expected_target {
                    return Err(ManagementError::ConcurrentChange);
                }
                let expected_type = if CANONICAL_DIRECTORIES.contains(name) {
                    libc::S_IFDIR
                } else {
                    libc::S_IFREG
                };
                let target_c = CString::new(expected_target.as_os_str().as_bytes())
                    .map_err(|_| ManagementError::ConcurrentChange)?;
                if unsafe { libc::stat(target_c.as_ptr(), &mut current) } != 0
                    || (current.st_mode & libc::S_IFMT) != expected_type
                {
                    return Err(ManagementError::ConcurrentChange);
                }
            }
        }

        for entry in &self.entries {
            if !entry.still_owned() {
                return Err(ManagementError::ConcurrentChange);
            }
        }
        Ok(())
    }

    pub fn commit(&mut self) {
        self.entries.clear();
        for (_, fd) in std::mem::take(&mut self.retained_parents) {
            unsafe {
                libc::close(fd);
            }
        }
    }

    pub fn rollback(&mut self) {
        for entry in self.entries.drain(..).rev() {
            entry.remove_if_unchanged();
        }
        for (_, fd) in std::mem::take(&mut self.retained_parents) {
            unsafe {
                libc::close(fd);
            }
        }
    }
}

impl Drop for PreparedWorkspace {
    fn drop(&mut self) {
        self.rollback();
    }
}

pub struct SharedProfileWorkspace;

impl SharedProfileWorkspace {
    /// Prepares `<registry>/accounts/<UUID>/claude` (mode `0700`) and links every non-denylisted
    /// entry in `<home>/.claude`, or prepares `<registry>/accounts/<UUID>/codex` for Codex.
    pub fn prepare(
        account_parent: &Path,
        home: &Path,
        codex: bool,
    ) -> Result<PreparedWorkspace, ManagementError> {
        let home_bytes = home.as_os_str().as_bytes();
        if !home_bytes.starts_with(b"/") || home_bytes.contains(&0) {
            return Err(ManagementError::InvalidDirectory);
        }
        let mut prepared = PreparedWorkspace::new(codex);
        let outcome = (|| -> Result<(), ManagementError> {
            let accounts_dir = account_parent
                .parent()
                .ok_or(ManagementError::InvalidDirectory)?;
            let managed_base = accounts_dir
                .parent()
                .ok_or(ManagementError::InvalidDirectory)?;
            let base_fd = open_directory(managed_base, false)?;
            let _base_close = FdClose(base_fd);

            let accounts_fd = ensure_dir(base_fd, "accounts", &mut prepared, false, true)?;
            let _accounts_close = FdClose(accounts_fd);

            let account_name = account_parent
                .file_name()
                .and_then(|s| s.to_str())
                .ok_or(ManagementError::InvalidDirectory)?;
            if Uuid::parse_str(account_name).is_err() {
                return Err(ManagementError::InvalidDirectory);
            }
            let account_name_c =
                CString::new(account_name).map_err(|_| ManagementError::InvalidDirectory)?;
            if unsafe { libc::mkdirat(accounts_fd, account_name_c.as_ptr(), 0o700) } != 0 {
                return Err(ManagementError::DirectoryExists);
            }
            prepared.record(accounts_fd, account_name, OwnedKind::Directory)?;

            let account_fd = unsafe {
                libc::openat(
                    accounts_fd,
                    account_name_c.as_ptr(),
                    libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
                )
            };
            if account_fd < 0 {
                return Err(ManagementError::IoFailure);
            }
            let _account_close = FdClose(account_fd);

            let leaf = if codex { "codex" } else { "claude" };
            let config_fd = ensure_dir(account_fd, leaf, &mut prepared, false, false)?;
            let _config_close = FdClose(config_fd);

            if codex {
                for fd in [config_fd, account_fd, accounts_fd, base_fd] {
                    if unsafe { libc::fsync(fd) } != 0 {
                        return Err(ManagementError::IoFailure);
                    }
                }
                let mut account_info: libc::stat = unsafe { std::mem::zeroed() };
                if unsafe { libc::fstat(config_fd, &mut account_info) } != 0 {
                    return Err(ManagementError::IoFailure);
                }
                prepared.account_directory = Some(account_parent.join(leaf));
                prepared.account_identity = Some(account_info);
                prepared.validate()?;
                return Ok(());
            }

            let home_fd = open_directory(home, true)?;
            let _home_close = FdClose(home_fd);
            let source_url = home.join(".claude");
            let source_fd = ensure_dir(home_fd, ".claude", &mut prepared, true, true)?;
            let _source_close = FdClose(source_fd);

            for name in CANONICAL_DIRECTORIES {
                let fd = ensure_dir(source_fd, name, &mut prepared, true, true)?;
                unsafe {
                    libc::close(fd);
                }
            }
            ensure_shared_file(source_fd, "history.jsonl", b"", &mut prepared)?;
            ensure_shared_file(source_fd, "settings.json", b"{}\n", &mut prepared)?;

            // Denylist-based sharing: link EVERY entry in `~/.claude` except per-profile
            // credentials, `.claude.json*`, locks, org policy/remote settings, and internal temps.
            let mut names: BTreeSet<String> = CANONICAL_DIRECTORIES
                .iter()
                .chain(CANONICAL_FILES.iter())
                .map(|s| (*s).to_owned())
                .collect();
            for entry in fs::read_dir(&source_url)
                .map_err(|_| ManagementError::IoFailure)?
                .filter_map(Result::ok)
            {
                let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
                    continue;
                };
                if !is_excluded_from_workspace_sharing(&name) {
                    names.insert(name);
                }
            }

            for name in &names {
                let target = source_url.join(name);
                let target_c = CString::new(target.as_os_str().as_bytes())
                    .map_err(|_| ManagementError::IoFailure)?;
                let name_c = CString::new(name.as_str()).map_err(|_| ManagementError::IoFailure)?;
                if unsafe { libc::symlinkat(target_c.as_ptr(), config_fd, name_c.as_ptr()) } != 0 {
                    return Err(ManagementError::IoFailure);
                }
                prepared.record(config_fd, name, OwnedKind::Link)?;
            }

            for fd in [
                config_fd,
                account_fd,
                accounts_fd,
                source_fd,
                home_fd,
                base_fd,
            ] {
                if unsafe { libc::fsync(fd) } != 0 {
                    return Err(ManagementError::IoFailure);
                }
            }
            let mut source_info: libc::stat = unsafe { std::mem::zeroed() };
            let mut account_info: libc::stat = unsafe { std::mem::zeroed() };
            if unsafe { libc::fstat(source_fd, &mut source_info) } != 0
                || unsafe { libc::fstat(config_fd, &mut account_info) } != 0
            {
                return Err(ManagementError::IoFailure);
            }
            prepared.account_directory = Some(account_parent.join("claude"));
            prepared.account_identity = Some(account_info);
            prepared.source_directory = Some(source_url);
            prepared.source_identity = Some(source_info);
            prepared.validate()?;
            Ok(())
        })();

        match outcome {
            Ok(()) => Ok(prepared),
            Err(err) => {
                prepared.rollback();
                Err(err)
            }
        }
    }

    /// Synchronizes all Claude profiles in the registry (default, managed, imported; excluding
    /// Codex):
    /// 1. Denylist-based `~/.claude/*` directory/file merge & symlinking (non-destructive backups).
    /// 2. `.claude.json` shared settings & MCP merge (preserving per-profile login/telemetry).
    /// 3. Optional generic MCP OAuth sync (`mcpOAuth` & `mcpOAuthClientConfig`, preserving
    ///    `claudeAiOauth` strictly per-profile).
    pub fn sync_all(
        home: impl AsRef<Path>,
        options: &SharedWorkspaceSyncOptions,
    ) -> Result<SharedWorkspaceSyncReport, MonitorError> {
        let home = home.as_ref();
        let home_str = home.to_string_lossy();
        if !valid_path(&home_str) {
            return Err(MonitorError::Io(
                "home directory must be an absolute path".to_owned(),
            ));
        }

        let _lock = if options.dry_run {
            None
        } else {
            Some(SharedStateLock::acquire(home)?)
        };

        let all_profiles = if options.dry_run {
            ProfileStore::load_readonly(home)?
        } else {
            ProfileStore::load(home)?
        };
        let claude_profiles: Vec<Profile> = all_profiles
            .into_iter()
            .filter(is_sharable_claude_profile)
            .collect();

        let mut report = SharedWorkspaceSyncReport {
            dry_run: options.dry_run,
            profiles_scanned: claude_profiles.len(),
            ..Default::default()
        };

        let backup_root = match &options.backup_dir {
            Some(dir) => dir.clone(),
            None => {
                let ts = Utc::now().format("%Y%m%dT%H%M%SZ").to_string();
                ProfileStore::directory(home)
                    .join("shared-sync-backups")
                    .join(ts)
            }
        };

        // Layer 1: Denylist-based `~/.claude` directory sharing.
        sync_workspaces_for_profiles(
            &claude_profiles,
            home,
            options.dry_run,
            &backup_root,
            &mut report,
        );

        // Layer 2: `.claude.json` shared settings & MCP merge.
        sync_claude_json_all(&claude_profiles, home, options.dry_run, &mut report);

        // Layer 3: Generic MCP OAuth sync (`mcpOAuth` & `mcpOAuthClientConfig`).
        if options.sync_mcp_oauth {
            sync_mcp_oauth_all(&claude_profiles, home, options.dry_run, &mut report);
        }

        Ok(report)
    }

    /// Fast pre-launch sync run before `claudock run` / `launch-bound` for a Claude profile.
    /// Never fails the launch; returns non-secret warnings only.
    /// Set `CLAUDOCK_NO_SYNC=1` to bypass.
    pub fn sync_for_launch(profile: &Profile, home: impl AsRef<Path>) -> Vec<String> {
        if std::env::var("CLAUDOCK_NO_SYNC").as_deref() == Ok("1") {
            return Vec::new();
        }
        if !is_sharable_claude_profile(profile) {
            return Vec::new();
        }
        let home = home.as_ref();
        let home_str = home.to_string_lossy();
        if !valid_path(&home_str) {
            return Vec::new();
        }

        let _lock = match SharedStateLock::acquire(home) {
            Ok(lock) => lock,
            Err(err) => {
                return vec![format!("pre-launch sync skipped: {err}")];
            }
        };

        let mut report = SharedWorkspaceSyncReport::default();
        let ts = Utc::now().format("%Y%m%dT%H%M%SZ").to_string();
        let backup_root = ProfileStore::directory(home)
            .join("shared-sync-backups")
            .join(ts);

        // Layer 1: Sync this profile's workspace with `~/.claude`.
        sync_workspaces_for_profiles(
            std::slice::from_ref(profile),
            home,
            false,
            &backup_root,
            &mut report,
        );

        let all_profiles = ProfileStore::load(home).unwrap_or_else(|_| vec![profile.clone()]);

        // Layer 2: Pull/merge `.claude.json` shared settings & MCP.
        sync_claude_json_for_launch(profile, &all_profiles, home, &mut report);

        // Layer 3: Sync `mcpOAuth` & `mcpOAuthClientConfig` if accessible.
        sync_mcp_oauth_for_launch(profile, &all_profiles, home, &mut report);

        report.warnings
    }
}

// ---------------------------------------------------------------------------
// Layer 1: Denylist-Based Non-Destructive Workspace Sync Helpers
// ---------------------------------------------------------------------------

fn sync_workspaces_for_profiles(
    profiles: &[Profile],
    home: &Path,
    dry_run: bool,
    backup_root: &Path,
    report: &mut SharedWorkspaceSyncReport,
) {
    let claude_dir = home.join(".claude");
    if !dry_run && let Err(err) = ensure_dir_0700(&claude_dir) {
        report
            .warnings
            .push(format!("could not prepare {}: {err}", claude_dir.display()));
        return;
    }

    if claude_dir.exists() && !is_safe_owned_directory(&claude_dir) {
        report.warnings.push(format!(
            "skipped workspace sync: {} is not a safe user-owned directory",
            claude_dir.display()
        ));
        return;
    }

    // Track all non-denylisted entries present (or virtually promoted in dry_run) in `~/.claude`.
    let mut virtual_canonical: BTreeSet<String> = read_sharable_entry_names(&claude_dir);

    // Filter to non-default profiles with valid, non-symlinked, existing directories.
    let mut non_default_profiles: Vec<(&Profile, PathBuf)> = Vec::new();
    for profile in profiles {
        let config_dir = PathBuf::from(&profile.config_directory);
        let Ok(lmeta) = fs::symlink_metadata(&config_dir) else {
            if config_dir == claude_dir {
                continue;
            }
            report.warnings.push(format!(
                "{}: skipped workspace sync (config directory missing)",
                profile.command
            ));
            continue;
        };
        if lmeta.file_type().is_symlink() {
            report.warnings.push(format!(
                "{}: skipped workspace sync (refused to modify symlinked config directory)",
                profile.command
            ));
            continue;
        }
        if !lmeta.file_type().is_dir() {
            report.warnings.push(format!(
                "{}: skipped workspace sync (config path is not a directory)",
                profile.command
            ));
            continue;
        }
        if config_dir == claude_dir || same_directory_identity(&config_dir, &claude_dir) {
            // Default profile IS `~/.claude`; never symlink it to itself.
            continue;
        }
        if !is_safe_owned_directory(&config_dir) {
            report.warnings.push(format!(
                "{}: skipped workspace sync (config directory ownership/permissions unsafe)",
                profile.command
            ));
            continue;
        }
        non_default_profiles.push((profile, config_dir));
    }

    let backups_before = report.backups_created;

    // Phase 1a: Merge each non-default profile's existing non-denylisted entries into `~/.claude`
    // BEFORE initializing empty canonical defaults, so an existing `settings.json` / `history.jsonl`
    // from a profile is promoted directly if `~/.claude` didn't have one yet.
    let mut handled_per_profile: Vec<BTreeSet<String>> =
        vec![BTreeSet::new(); non_default_profiles.len()];
    for (idx, (profile, config_dir)) in non_default_profiles.iter().enumerate() {
        let profile_backup = backup_root.join(sanitize_backup_segment(&profile.name()));
        merge_profile_entries_into_canonical(
            profile,
            config_dir,
            &claude_dir,
            &profile_backup,
            dry_run,
            &mut virtual_canonical,
            &mut handled_per_profile[idx],
            report,
        );
    }

    // Phase 1b: Ensure all canonical directories & canonical files exist in `~/.claude`.
    ensure_canonical_workspace_entries(&claude_dir, dry_run, &mut virtual_canonical, report);

    // Phase 1c: Refresh actual `~/.claude` entries (when not dry_run) and link any missing entries
    // into each non-default profile.
    if !dry_run {
        virtual_canonical.extend(read_sharable_entry_names(&claude_dir));
    }
    for (idx, (profile, config_dir)) in non_default_profiles.iter().enumerate() {
        link_canonical_entries_into_profile(
            profile,
            config_dir,
            &claude_dir,
            &virtual_canonical,
            &handled_per_profile[idx],
            dry_run,
            report,
        );
    }

    if !dry_run && report.backups_created > backups_before && report.backup_directory.is_none() {
        report.backup_directory = Some(backup_root.to_string_lossy().into_owned());
    }
}

#[allow(clippy::too_many_arguments)]
fn merge_profile_entries_into_canonical(
    profile: &Profile,
    config_dir: &Path,
    claude_dir: &Path,
    profile_backup_dir: &Path,
    dry_run: bool,
    virtual_canonical: &mut BTreeSet<String>,
    handled: &mut BTreeSet<String>,
    report: &mut SharedWorkspaceSyncReport,
) {
    let entries = read_sharable_entry_names(config_dir);
    for name in entries {
        let profile_entry = config_dir.join(&name);
        let canonical_entry = claude_dir.join(&name);

        let Ok(profile_lmeta) = fs::symlink_metadata(&profile_entry) else {
            continue;
        };

        // Already a symlink pointing to `~/.claude/<name>`? Pure no-op!
        if profile_lmeta.file_type().is_symlink() {
            if is_symlink_to(&profile_entry, config_dir, &canonical_entry) {
                handled.insert(name);
                continue;
            }
            if would_create_symlink_cycle(&canonical_entry, config_dir) {
                report.warnings.push(format!(
                    "{}: skipped {} to avoid symlink cycle",
                    profile.command, name
                ));
                handled.insert(name);
                continue;
            }
            let canonical_exists =
                fs::symlink_metadata(&canonical_entry).is_ok() || virtual_canonical.contains(&name);
            if !canonical_exists {
                if !dry_run {
                    if let Err(err) = move_entry(&profile_entry, &canonical_entry) {
                        report.warnings.push(format!(
                            "{}: failed to move symlink {name} ({err})",
                            profile.command
                        ));
                        continue;
                    }
                    if let Err(err) = std::os::unix::fs::symlink(&canonical_entry, &profile_entry) {
                        report.warnings.push(format!(
                            "{}: failed to link {name} ({err})",
                            profile.command
                        ));
                        continue;
                    }
                }
                virtual_canonical.insert(name.clone());
                handled.insert(name);
                report.entries_merged += 1;
                report.links_created += 1;
            } else {
                if !dry_run {
                    if let Err(err) = archive_entry(&profile_entry, &profile_backup_dir.join(&name))
                    {
                        report.warnings.push(format!(
                            "{}: failed to back up symlink {name} ({err})",
                            profile.command
                        ));
                        continue;
                    }
                    if let Err(err) =
                        replace_file_with_symlink_atomic(&profile_entry, &canonical_entry)
                    {
                        report.warnings.push(format!(
                            "{}: failed to link {name} ({err})",
                            profile.command
                        ));
                        continue;
                    }
                }
                handled.insert(name);
                report.entries_merged += 1;
                report.backups_created += 1;
                report.links_created += 1;
            }
            continue;
        }

        if would_create_symlink_cycle(&canonical_entry, config_dir) {
            report.warnings.push(format!(
                "{}: skipped {} to avoid symlink cycle",
                profile.command, name
            ));
            handled.insert(name);
            continue;
        }

        let canonical_lmeta = fs::symlink_metadata(&canonical_entry).ok();
        if canonical_lmeta.is_none() && !virtual_canonical.contains(&name) {
            // Canonical entry does not exist yet: move directly into `~/.claude` and symlink.
            if !dry_run {
                if let Err(err) = move_entry(&profile_entry, &canonical_entry) {
                    report.warnings.push(format!(
                        "{}: failed to move {name} into shared workspace ({err})",
                        profile.command
                    ));
                    continue;
                }
                if let Err(err) = std::os::unix::fs::symlink(&canonical_entry, &profile_entry) {
                    report.warnings.push(format!(
                        "{}: failed to symlink {name} ({err})",
                        profile.command
                    ));
                    continue;
                }
            }
            virtual_canonical.insert(name.clone());
            handled.insert(name);
            report.entries_merged += 1;
            report.links_created += 1;
            continue;
        }

        // In dry_run, if canonical only virtually exists from an earlier profile in this same pass,
        // count as merged + linked (with backup for non-history files).
        if canonical_lmeta.is_none() && dry_run {
            handled.insert(name.clone());
            report.entries_merged += 1;
            report.links_created += 1;
            if profile_lmeta.file_type().is_file() && name != "history.jsonl" {
                report.backups_created += 1;
            }
            continue;
        }

        let canonical_meta = fs::metadata(&canonical_entry).ok();
        if profile_lmeta.file_type().is_dir() && canonical_meta.as_ref().is_some_and(|m| m.is_dir())
        {
            // Both are directories: recursively merge into `~/.claude/<name>`, then symlink.
            let merge_res = merge_directory_into(
                &profile_entry,
                &canonical_entry,
                &profile_backup_dir.join(&name),
                dry_run,
                report,
            );
            if let Err(err) = merge_res {
                report.warnings.push(format!(
                    "{}: failed to merge directory {name} ({err})",
                    profile.command
                ));
                continue;
            }
            if !dry_run
                && let Err(err) = replace_empty_dir_with_symlink(&profile_entry, &canonical_entry)
            {
                report.warnings.push(format!(
                    "{}: failed to replace directory {name} with symlink ({err})",
                    profile.command
                ));
                continue;
            }
            handled.insert(name);
            report.entries_merged += 1;
            report.links_created += 1;
        } else if profile_lmeta.file_type().is_file()
            && canonical_meta.as_ref().is_some_and(|m| m.is_file())
        {
            // Both are regular files.
            if name == "history.jsonl" {
                if !dry_run {
                    if let Err(err) = merge_history_jsonl(&profile_entry, &canonical_entry) {
                        report.warnings.push(format!(
                            "{}: failed to merge history.jsonl ({err})",
                            profile.command
                        ));
                        continue;
                    }
                    if let Err(err) =
                        replace_file_with_symlink_atomic(&profile_entry, &canonical_entry)
                    {
                        report.warnings.push(format!(
                            "{}: failed to symlink history.jsonl ({err})",
                            profile.command
                        ));
                        continue;
                    }
                }
                handled.insert(name);
                report.entries_merged += 1;
                report.links_created += 1;
            } else {
                let identical = files_identical(&profile_entry, &canonical_entry).unwrap_or(false);
                let canonical_empty = canonical_meta.as_ref().is_some_and(|m| m.len() == 0);
                let profile_non_empty = profile_lmeta.len() > 0;

                if identical {
                    if !dry_run
                        && let Err(err) =
                            replace_file_with_symlink_atomic(&profile_entry, &canonical_entry)
                    {
                        report.warnings.push(format!(
                            "{}: failed to symlink {name} ({err})",
                            profile.command
                        ));
                        continue;
                    }
                    handled.insert(name);
                    report.entries_merged += 1;
                    report.links_created += 1;
                } else if canonical_empty && profile_non_empty {
                    if !dry_run {
                        if let Err(err) = copy_file_atomic(&profile_entry, &canonical_entry) {
                            report.warnings.push(format!(
                                "{}: failed to adopt {name} ({err})",
                                profile.command
                            ));
                            continue;
                        }
                        if let Err(err) =
                            replace_file_with_symlink_atomic(&profile_entry, &canonical_entry)
                        {
                            report.warnings.push(format!(
                                "{}: failed to symlink {name} ({err})",
                                profile.command
                            ));
                            continue;
                        }
                    }
                    handled.insert(name);
                    report.entries_merged += 1;
                    report.links_created += 1;
                } else {
                    if !dry_run {
                        if let Err(err) =
                            archive_entry(&profile_entry, &profile_backup_dir.join(&name))
                        {
                            report.warnings.push(format!(
                                "{}: failed to archive displaced {name} ({err})",
                                profile.command
                            ));
                            continue;
                        }
                        if let Err(err) =
                            replace_file_with_symlink_atomic(&profile_entry, &canonical_entry)
                        {
                            report.warnings.push(format!(
                                "{}: failed to symlink {name} ({err})",
                                profile.command
                            ));
                            continue;
                        }
                    }
                    handled.insert(name);
                    report.entries_merged += 1;
                    report.backups_created += 1;
                    report.links_created += 1;
                }
            }
        } else {
            // Mismatched types (file vs dir, etc.): preserve displaced profile copy in backup dir.
            if !dry_run {
                if let Err(err) = archive_entry(&profile_entry, &profile_backup_dir.join(&name)) {
                    report.warnings.push(format!(
                        "{}: failed to archive {name} ({err})",
                        profile.command
                    ));
                    continue;
                }
                let rm_res = if profile_lmeta.file_type().is_dir() {
                    fs::remove_dir_all(&profile_entry)
                } else {
                    fs::remove_file(&profile_entry)
                };
                if let Err(err) = rm_res {
                    report.warnings.push(format!(
                        "{}: failed to clear {name} after backup ({err})",
                        profile.command
                    ));
                    continue;
                }
                if let Err(err) = std::os::unix::fs::symlink(&canonical_entry, &profile_entry) {
                    report.warnings.push(format!(
                        "{}: failed to symlink {name} ({err})",
                        profile.command
                    ));
                    continue;
                }
            }
            handled.insert(name);
            report.entries_merged += 1;
            report.backups_created += 1;
            report.links_created += 1;
        }
    }
}

fn ensure_canonical_workspace_entries(
    claude_dir: &Path,
    dry_run: bool,
    virtual_canonical: &mut BTreeSet<String>,
    report: &mut SharedWorkspaceSyncReport,
) {
    for &dir_name in CANONICAL_DIRECTORIES {
        let path = claude_dir.join(dir_name);
        if fs::symlink_metadata(&path).is_err() {
            if !dry_run && let Err(err) = ensure_dir_0700(&path) {
                report.warnings.push(format!(
                    "could not create shared directory {}: {err}",
                    path.display()
                ));
                continue;
            }
            virtual_canonical.insert(dir_name.to_owned());
        } else {
            virtual_canonical.insert(dir_name.to_owned());
        }
    }
    for (file_name, initial) in [
        ("history.jsonl", b"".as_slice()),
        ("settings.json", b"{}\n"),
    ] {
        let path = claude_dir.join(file_name);
        if fs::symlink_metadata(&path).is_err() {
            if !dry_run && let Err(err) = create_file_if_missing_atomic(&path, initial) {
                report.warnings.push(format!(
                    "could not create shared file {}: {err}",
                    path.display()
                ));
                continue;
            }
            virtual_canonical.insert(file_name.to_owned());
        } else {
            virtual_canonical.insert(file_name.to_owned());
        }
    }
}

fn link_canonical_entries_into_profile(
    profile: &Profile,
    config_dir: &Path,
    claude_dir: &Path,
    canonical_names: &BTreeSet<String>,
    handled: &BTreeSet<String>,
    dry_run: bool,
    report: &mut SharedWorkspaceSyncReport,
) {
    for name in canonical_names {
        if handled.contains(name) || is_excluded_from_workspace_sharing(name) {
            continue;
        }
        let profile_entry = config_dir.join(name);
        if fs::symlink_metadata(&profile_entry).is_ok() {
            continue;
        }
        let canonical_entry = claude_dir.join(name);
        if would_create_symlink_cycle(&canonical_entry, config_dir) {
            report.warnings.push(format!(
                "{}: skipped linking {name} to avoid symlink cycle",
                profile.command
            ));
            continue;
        }
        if !dry_run && let Err(err) = std::os::unix::fs::symlink(&canonical_entry, &profile_entry) {
            report.warnings.push(format!(
                "{}: failed to link {name} ({err})",
                profile.command
            ));
            continue;
        }
        report.links_created += 1;
    }
}

fn merge_directory_into(
    src_dir: &Path,
    dst_dir: &Path,
    backup_dir: &Path,
    dry_run: bool,
    report: &mut SharedWorkspaceSyncReport,
) -> std::io::Result<()> {
    let mut children: Vec<String> = fs::read_dir(src_dir)?
        .filter_map(Result::ok)
        .filter_map(|e| e.file_name().to_str().map(str::to_owned))
        .collect();
    children.sort();

    for child_name in children {
        let src_child = src_dir.join(&child_name);
        if child_name == ".DS_Store" {
            if !dry_run {
                let _ = fs::remove_file(&src_child);
            }
            continue;
        }
        let dst_child = dst_dir.join(&child_name);
        let child_backup = backup_dir.join(&child_name);

        let Ok(src_lmeta) = fs::symlink_metadata(&src_child) else {
            continue;
        };
        let dst_lmeta = fs::symlink_metadata(&dst_child).ok();

        if dst_lmeta.is_none() {
            if !dry_run {
                move_entry(&src_child, &dst_child)?;
            }
            continue;
        }

        let dst_meta = fs::metadata(&dst_child).ok();
        if src_lmeta.file_type().is_dir() && dst_meta.as_ref().is_some_and(|m| m.is_dir()) {
            merge_directory_into(&src_child, &dst_child, &child_backup, dry_run, report)?;
            if !dry_run {
                let _ = fs::remove_dir(&src_child);
            }
        } else if src_lmeta.file_type().is_file() && dst_meta.as_ref().is_some_and(|m| m.is_file())
        {
            if files_identical(&src_child, &dst_child).unwrap_or(false) {
                if !dry_run {
                    fs::remove_file(&src_child)?;
                }
            } else if child_name == "history.jsonl" {
                if !dry_run {
                    merge_history_jsonl(&src_child, &dst_child)?;
                    fs::remove_file(&src_child)?;
                }
            } else if child_name.ends_with(".jsonl") {
                let dst_len = dst_meta.as_ref().map_or(0, fs::Metadata::len);
                if src_lmeta.len() > dst_len {
                    if !dry_run {
                        archive_entry(&dst_child, &child_backup)?;
                        copy_file_atomic(&src_child, &dst_child)?;
                        fs::remove_file(&src_child)?;
                    }
                    report.backups_created += 1;
                } else {
                    if !dry_run {
                        archive_entry(&src_child, &child_backup)?;
                        fs::remove_file(&src_child)?;
                    }
                    report.backups_created += 1;
                }
            } else {
                let src_mtime = src_lmeta.modified().unwrap_or(UNIX_EPOCH);
                let dst_mtime = dst_meta
                    .as_ref()
                    .and_then(|m| m.modified().ok())
                    .unwrap_or(UNIX_EPOCH);
                let dst_empty = dst_meta.as_ref().is_some_and(|m| m.len() == 0);
                if src_mtime > dst_mtime || (dst_empty && src_lmeta.len() > 0) {
                    if !dry_run {
                        if !dst_empty {
                            archive_entry(&dst_child, &child_backup)?;
                        }
                        copy_file_atomic(&src_child, &dst_child)?;
                        fs::remove_file(&src_child)?;
                    }
                    if !dst_empty {
                        report.backups_created += 1;
                    }
                } else {
                    if !dry_run {
                        archive_entry(&src_child, &child_backup)?;
                        fs::remove_file(&src_child)?;
                    }
                    report.backups_created += 1;
                }
            }
        } else {
            // Symlink or mismatched type inside directory: archive profile copy, keep canonical.
            if !dry_run {
                archive_entry(&src_child, &child_backup)?;
                if src_lmeta.file_type().is_dir() {
                    fs::remove_dir_all(&src_child)?;
                } else {
                    fs::remove_file(&src_child)?;
                }
            }
            report.backups_created += 1;
        }
    }
    Ok(())
}

fn read_sharable_entry_names(dir: &Path) -> BTreeSet<String> {
    let Ok(entries) = fs::read_dir(dir) else {
        return BTreeSet::new();
    };
    let mut names = BTreeSet::new();
    for entry in entries.filter_map(Result::ok) {
        let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
            continue;
        };
        if !is_excluded_from_workspace_sharing(&name) {
            names.insert(name);
        }
    }
    names
}

fn ensure_dir_0700(dir: &Path) -> std::io::Result<()> {
    match fs::symlink_metadata(dir) {
        Ok(meta) => {
            if meta.file_type().is_dir() {
                return Ok(());
            }
            if meta.file_type().is_symlink() && fs::metadata(dir).is_ok_and(|m| m.is_dir()) {
                return Ok(());
            }
            Err(std::io::Error::new(
                std::io::ErrorKind::AlreadyExists,
                "path exists and is not a directory",
            ))
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            fs::create_dir_all(dir)?;
            fs::set_permissions(dir, fs::Permissions::from_mode(0o700))?;
            Ok(())
        }
        Err(e) => Err(e),
    }
}

fn is_safe_owned_directory(dir: &Path) -> bool {
    let Ok(meta) = fs::metadata(dir) else {
        return false;
    };
    meta.is_dir()
        && meta.uid() == unsafe { libc::geteuid() }
        && (meta.permissions().mode() & 0o022) == 0
}

fn same_directory_identity(first: &Path, second: &Path) -> bool {
    let (Ok(a), Ok(b)) = (fs::metadata(first), fs::metadata(second)) else {
        return false;
    };
    a.dev() == b.dev() && a.ino() == b.ino()
}

fn is_symlink_to(link_path: &Path, link_parent: &Path, expected_target: &Path) -> bool {
    let Ok(raw_target) = fs::read_link(link_path) else {
        return false;
    };
    if raw_target == expected_target {
        return true;
    }
    let resolved_target = if raw_target.is_absolute() {
        raw_target
    } else {
        link_parent.join(raw_target)
    };
    if resolved_target == expected_target {
        return true;
    }
    if let (Ok(c_link), Ok(c_exp)) = (
        fs::canonicalize(link_path),
        fs::canonicalize(expected_target),
    ) {
        return c_link == c_exp;
    }
    false
}

fn would_create_symlink_cycle(canonical_entry: &Path, config_dir: &Path) -> bool {
    let Ok(lmeta) = fs::symlink_metadata(canonical_entry) else {
        return false;
    };
    if !lmeta.file_type().is_symlink() {
        return false;
    }
    let Ok(resolved_target) = fs::canonicalize(canonical_entry) else {
        return false;
    };
    let Ok(resolved_cfg) = fs::canonicalize(config_dir) else {
        return false;
    };
    resolved_target.starts_with(&resolved_cfg)
}

fn sanitize_backup_segment(name: &str) -> String {
    let cleaned: String = name
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect();
    if cleaned.is_empty() {
        "profile".to_owned()
    } else {
        cleaned
    }
}

fn unique_backup_path(dest: &Path) -> PathBuf {
    if fs::symlink_metadata(dest).is_err() {
        return dest.to_path_buf();
    }
    let file_name = dest
        .file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| "backup".to_owned());
    let parent = dest.parent().unwrap_or_else(|| Path::new("/"));
    for idx in 1..10_000 {
        let candidate = parent.join(format!("{file_name}.bak-{idx}"));
        if fs::symlink_metadata(&candidate).is_err() {
            return candidate;
        }
    }
    parent.join(format!("{file_name}.bak-{}", Uuid::new_v4()))
}

fn archive_entry(src: &Path, dest: &Path) -> std::io::Result<()> {
    let actual_dest = unique_backup_path(dest);
    if let Some(parent) = actual_dest.parent() {
        fs::create_dir_all(parent)?;
        let _ = fs::set_permissions(parent, fs::Permissions::from_mode(0o700));
    }
    copy_entry_recursive(src, &actual_dest)
}

fn move_entry(src: &Path, dst: &Path) -> std::io::Result<()> {
    match fs::rename(src, dst) {
        Ok(()) => Ok(()),
        Err(err) if err.raw_os_error() == Some(libc::EXDEV) => {
            let parent = dst.parent().ok_or_else(|| {
                std::io::Error::new(std::io::ErrorKind::InvalidInput, "missing dst parent")
            })?;
            let tmp = parent.join(format!(".claudock-move-{}", Uuid::new_v4()));
            if let Err(copy_err) = copy_entry_recursive(src, &tmp) {
                let _ = remove_entry_any(&tmp);
                return Err(copy_err);
            }
            if let Err(ren_err) = fs::rename(&tmp, dst) {
                let _ = remove_entry_any(&tmp);
                return Err(ren_err);
            }
            remove_entry_any(src)?;
            Ok(())
        }
        Err(err) => Err(err),
    }
}

fn copy_entry_recursive(src: &Path, dst: &Path) -> std::io::Result<()> {
    let meta = fs::symlink_metadata(src)?;
    if meta.file_type().is_symlink() {
        let target = fs::read_link(src)?;
        std::os::unix::fs::symlink(target, dst)?;
        return Ok(());
    }
    if meta.file_type().is_dir() {
        fs::create_dir_all(dst)?;
        let mode = meta.permissions().mode() & 0o700;
        let _ = fs::set_permissions(
            dst,
            fs::Permissions::from_mode(if mode == 0 { 0o700 } else { mode }),
        );
        for entry in fs::read_dir(src)? {
            let entry = entry?;
            copy_entry_recursive(&entry.path(), &dst.join(entry.file_name()))?;
        }
        return Ok(());
    }
    if meta.file_type().is_file() {
        let mut reader = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
            .open(src)?;
        let mut writer = OpenOptions::new()
            .create_new(true)
            .write(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
            .open(dst)?;
        std::io::copy(&mut reader, &mut writer)?;
        writer.set_permissions(fs::Permissions::from_mode(0o600))?;
        writer.sync_all()?;
        return Ok(());
    }
    Err(std::io::Error::new(
        std::io::ErrorKind::InvalidInput,
        "unsupported filesystem entry type",
    ))
}

fn remove_entry_any(path: &Path) -> std::io::Result<()> {
    let meta = fs::symlink_metadata(path)?;
    if meta.file_type().is_dir() {
        fs::remove_dir_all(path)
    } else {
        fs::remove_file(path)
    }
}

fn copy_file_atomic(src: &Path, dst: &Path) -> std::io::Result<()> {
    let parent = dst.parent().ok_or_else(|| {
        std::io::Error::new(std::io::ErrorKind::InvalidInput, "missing parent directory")
    })?;
    let tmp = parent.join(format!(".claudock-sync-tmp-{}", Uuid::new_v4()));
    let mut reader = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(src)?;
    let mut writer = OpenOptions::new()
        .create_new(true)
        .write(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(&tmp)?;
    let res = (|| -> std::io::Result<()> {
        std::io::copy(&mut reader, &mut writer)?;
        writer.set_permissions(fs::Permissions::from_mode(0o600))?;
        writer.sync_all()?;
        Ok(())
    })();
    drop(writer);
    if let Err(err) = res {
        let _ = fs::remove_file(&tmp);
        return Err(err);
    }
    if let Err(err) = fs::rename(&tmp, dst) {
        let _ = fs::remove_file(&tmp);
        return Err(err);
    }
    Ok(())
}

fn create_file_if_missing_atomic(dest: &Path, content: &[u8]) -> std::io::Result<()> {
    if fs::symlink_metadata(dest).is_ok() {
        return Ok(());
    }
    let parent = dest.parent().ok_or_else(|| {
        std::io::Error::new(std::io::ErrorKind::InvalidInput, "missing parent directory")
    })?;
    let tmp = parent.join(format!(".claudock-sync-tmp-{}", Uuid::new_v4()));
    let mut file = OpenOptions::new()
        .create_new(true)
        .write(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(&tmp)?;
    let res = (|| -> std::io::Result<()> {
        file.write_all(content)?;
        file.set_permissions(fs::Permissions::from_mode(0o600))?;
        file.sync_all()?;
        Ok(())
    })();
    drop(file);
    if let Err(err) = res {
        let _ = fs::remove_file(&tmp);
        return Err(err);
    }
    let parent_c = CString::new(parent.as_os_str().as_bytes())
        .map_err(|_| std::io::Error::new(std::io::ErrorKind::InvalidInput, "invalid parent"))?;
    let parent_fd = unsafe {
        libc::open(
            parent_c.as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC,
        )
    };
    if parent_fd < 0 {
        let _ = fs::remove_file(&tmp);
        return Err(std::io::Error::last_os_error());
    }
    let _close = FdClose(parent_fd);
    let tmp_name = tmp
        .file_name()
        .and_then(|s| s.to_str())
        .ok_or_else(|| std::io::Error::new(std::io::ErrorKind::InvalidInput, "invalid tmp"))?;
    let dst_name = dest
        .file_name()
        .and_then(|s| s.to_str())
        .ok_or_else(|| std::io::Error::new(std::io::ErrorKind::InvalidInput, "invalid dst"))?;
    let tmp_c = CString::new(tmp_name)
        .map_err(|_| std::io::Error::new(std::io::ErrorKind::InvalidInput, "invalid tmp"))?;
    let dst_c = CString::new(dst_name)
        .map_err(|_| std::io::Error::new(std::io::ErrorKind::InvalidInput, "invalid dst"))?;
    match rename_exclusive(parent_fd, &tmp_c, &dst_c) {
        Ok(()) => Ok(()),
        Err(libc::EEXIST) => {
            let _ = fs::remove_file(&tmp);
            Ok(())
        }
        Err(code) => {
            let _ = fs::remove_file(&tmp);
            Err(std::io::Error::from_raw_os_error(code))
        }
    }
}

fn replace_file_with_symlink_atomic(file_path: &Path, target: &Path) -> std::io::Result<()> {
    let parent = file_path.parent().ok_or_else(|| {
        std::io::Error::new(std::io::ErrorKind::InvalidInput, "missing parent directory")
    })?;
    let tmp_link = parent.join(format!(".claudock-link-{}", Uuid::new_v4()));
    std::os::unix::fs::symlink(target, &tmp_link)?;
    if let Err(err) = fs::rename(&tmp_link, file_path) {
        let _ = fs::remove_file(&tmp_link);
        return Err(err);
    }
    Ok(())
}

fn replace_empty_dir_with_symlink(dir_path: &Path, target: &Path) -> std::io::Result<()> {
    let parent = dir_path.parent().ok_or_else(|| {
        std::io::Error::new(std::io::ErrorKind::InvalidInput, "missing parent directory")
    })?;
    let quarantine = parent.join(format!(".claudock-move-{}", Uuid::new_v4()));
    fs::rename(dir_path, &quarantine)?;
    if let Err(err) = std::os::unix::fs::symlink(target, dir_path) {
        let _ = fs::rename(&quarantine, dir_path);
        return Err(err);
    }
    let _ = fs::remove_dir(&quarantine);
    Ok(())
}

fn files_identical(first: &Path, second: &Path) -> std::io::Result<bool> {
    let m1 = fs::metadata(first)?;
    let m2 = fs::metadata(second)?;
    if m1.len() != m2.len() {
        return Ok(false);
    }
    let mut f1 = File::open(first)?;
    let mut f2 = File::open(second)?;
    let mut b1 = [0u8; 16_384];
    let mut b2 = [0u8; 16_384];
    loop {
        let n1 = f1.read(&mut b1)?;
        let n2 = f2.read(&mut b2)?;
        if n1 != n2 || b1[..n1] != b2[..n2] {
            return Ok(false);
        }
        if n1 == 0 {
            return Ok(true);
        }
    }
}

fn merge_history_jsonl(profile_history: &Path, canonical_history: &Path) -> std::io::Result<()> {
    let mut seen: HashSet<Vec<u8>> = HashSet::new();
    let mut lines: Vec<Vec<u8>> = Vec::new();
    let mut added_from_profile = false;

    for (idx, path) in [canonical_history, profile_history].into_iter().enumerate() {
        let file = File::open(path)?;
        let mut reader = BufReader::new(file);
        let mut buf = Vec::new();
        loop {
            buf.clear();
            let n = reader.read_until(b'\n', &mut buf)?;
            if n == 0 {
                break;
            }
            while matches!(buf.last(), Some(b'\n' | b'\r')) {
                buf.pop();
            }
            if buf.is_empty() {
                continue;
            }
            if seen.insert(buf.clone()) {
                lines.push(buf.clone());
                if idx == 1 {
                    added_from_profile = true;
                }
            }
        }
    }

    if !added_from_profile {
        return Ok(());
    }

    let parent = canonical_history.parent().ok_or_else(|| {
        std::io::Error::new(std::io::ErrorKind::InvalidInput, "missing parent directory")
    })?;
    let tmp = parent.join(format!(".claudock-history-{}.tmp", Uuid::new_v4()));
    let mut file = OpenOptions::new()
        .create_new(true)
        .write(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(&tmp)?;
    let write_res = (|| -> std::io::Result<()> {
        for line in &lines {
            file.write_all(line)?;
            file.write_all(b"\n")?;
        }
        file.set_permissions(fs::Permissions::from_mode(0o600))?;
        file.sync_all()?;
        Ok(())
    })();
    drop(file);
    if let Err(err) = write_res {
        let _ = fs::remove_file(&tmp);
        return Err(err);
    }
    if let Err(err) = fs::rename(&tmp, canonical_history) {
        let _ = fs::remove_file(&tmp);
        return Err(err);
    }
    Ok(())
}

struct FdClose(RawFd);
impl Drop for FdClose {
    fn drop(&mut self) {
        unsafe {
            libc::close(self.0);
        }
    }
}

fn open_directory(path: &Path, allow_link: bool) -> Result<RawFd, ManagementError> {
    let path_c =
        CString::new(path.as_os_str().as_bytes()).map_err(|_| ManagementError::InvalidDirectory)?;
    let flags = libc::O_RDONLY
        | libc::O_DIRECTORY
        | libc::O_CLOEXEC
        | if allow_link { 0 } else { libc::O_NOFOLLOW };
    let fd = unsafe { libc::open(path_c.as_ptr(), flags) };
    if fd < 0 {
        return Err(ManagementError::InvalidDirectory);
    }
    if let Err(err) = validate_directory_fd(fd) {
        unsafe {
            libc::close(fd);
        }
        return Err(err);
    }
    Ok(fd)
}

fn validate_directory_fd(fd: RawFd) -> Result<(), ManagementError> {
    let mut info: libc::stat = unsafe { std::mem::zeroed() };
    if unsafe { libc::fstat(fd, &mut info) } != 0
        || (info.st_mode & libc::S_IFMT) != libc::S_IFDIR
        || info.st_uid != unsafe { libc::geteuid() }
        || (info.st_mode & 0o022) != 0
    {
        return Err(ManagementError::InvalidDirectory);
    }
    Ok(())
}

fn ensure_dir(
    parent: RawFd,
    name: &str,
    prepared: &mut PreparedWorkspace,
    allow_existing_link: bool,
    allow_existing: bool,
) -> Result<RawFd, ManagementError> {
    let name_c = CString::new(name).map_err(|_| ManagementError::InvalidDirectory)?;
    if unsafe { libc::mkdirat(parent, name_c.as_ptr(), 0o700) } == 0 {
        prepared.record(parent, name, OwnedKind::Directory)?;
    } else {
        let errno = std::io::Error::last_os_error().raw_os_error().unwrap_or(0);
        if errno != libc::EEXIST || !allow_existing {
            return Err(ManagementError::IoFailure);
        }
    }
    let flags = libc::O_RDONLY
        | libc::O_DIRECTORY
        | libc::O_CLOEXEC
        | if allow_existing_link {
            0
        } else {
            libc::O_NOFOLLOW
        };
    let fd = unsafe { libc::openat(parent, name_c.as_ptr(), flags) };
    if fd < 0 {
        return Err(ManagementError::InvalidDirectory);
    }
    if let Err(err) = validate_directory_fd(fd) {
        unsafe {
            libc::close(fd);
        }
        return Err(err);
    }
    Ok(fd)
}

fn entry_exists(parent: RawFd, name: &str) -> bool {
    let Ok(name_c) = CString::new(name) else {
        return false;
    };
    let mut info: libc::stat = unsafe { std::mem::zeroed() };
    unsafe {
        libc::fstatat(
            parent,
            name_c.as_ptr(),
            &mut info,
            libc::AT_SYMLINK_NOFOLLOW,
        ) == 0
    }
}

fn ensure_shared_file(
    parent: RawFd,
    name: &str,
    initial: &[u8],
    prepared: &mut PreparedWorkspace,
) -> Result<(), ManagementError> {
    let name_c = CString::new(name).map_err(|_| ManagementError::InvalidDirectory)?;
    if !entry_exists(parent, name) {
        let tmp_str = format!(".claudock-shared-init-{}", Uuid::new_v4());
        let tmp_c = CString::new(tmp_str).map_err(|_| ManagementError::IoFailure)?;
        let fd = unsafe {
            libc::openat(
                parent,
                tmp_c.as_ptr(),
                libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL | libc::O_NOFOLLOW | libc::O_CLOEXEC,
                0o600 as libc::c_uint,
            )
        };
        if fd < 0 {
            return Err(ManagementError::IoFailure);
        }
        let mut published = false;
        let write_outcome = (|| -> Result<bool, ManagementError> {
            let mut offset = 0usize;
            while offset < initial.len() {
                let n = unsafe {
                    libc::write(
                        fd,
                        initial.as_ptr().add(offset).cast(),
                        initial.len() - offset,
                    )
                };
                if n < 0 {
                    if std::io::Error::last_os_error().raw_os_error() == Some(libc::EINTR) {
                        continue;
                    }
                    return Err(ManagementError::IoFailure);
                }
                if n == 0 {
                    return Err(ManagementError::IoFailure);
                }
                offset += n as usize;
            }
            if unsafe { libc::fsync(fd) } != 0 {
                return Err(ManagementError::IoFailure);
            }
            match rename_exclusive(parent, &tmp_c, &name_c) {
                Ok(()) => Ok(true),
                Err(libc::EEXIST) => Ok(false),
                Err(_) => Err(ManagementError::IoFailure),
            }
        })();

        if let Ok(true) = write_outcome {
            published = true;
        }
        if !published {
            let mut own: libc::stat = unsafe { std::mem::zeroed() };
            let mut cur: libc::stat = unsafe { std::mem::zeroed() };
            if unsafe { libc::fstat(fd, &mut own) } == 0
                && unsafe {
                    libc::fstatat(parent, tmp_c.as_ptr(), &mut cur, libc::AT_SYMLINK_NOFOLLOW)
                } == 0
                && same_identity(&own, &cur)
            {
                unsafe {
                    libc::unlinkat(parent, tmp_c.as_ptr(), 0);
                }
            }
        }
        unsafe {
            libc::close(fd);
        }
        if write_outcome? {
            prepared.record(parent, name, OwnedKind::File(initial.to_vec()))?;
            return Ok(());
        }
    }

    let mut info: libc::stat = unsafe { std::mem::zeroed() };
    if unsafe { libc::fstatat(parent, name_c.as_ptr(), &mut info, 0) } != 0
        || (info.st_mode & libc::S_IFMT) != libc::S_IFREG
    {
        return Err(ManagementError::InvalidDirectory);
    }
    Ok(())
}

fn rename_exclusive(parent_fd: RawFd, from: &CString, to: &CString) -> Result<(), i32> {
    #[cfg(target_os = "macos")]
    {
        const RENAME_EXCL: libc::c_uint = 0x0000_0004;
        if unsafe {
            renameatx_np(
                parent_fd,
                from.as_ptr(),
                parent_fd,
                to.as_ptr(),
                RENAME_EXCL,
            )
        } == 0
        {
            Ok(())
        } else {
            Err(std::io::Error::last_os_error()
                .raw_os_error()
                .unwrap_or(libc::EIO))
        }
    }
    #[cfg(target_os = "linux")]
    {
        if unsafe {
            libc::renameat2(
                parent_fd,
                from.as_ptr(),
                parent_fd,
                to.as_ptr(),
                libc::RENAME_NOREPLACE,
            )
        } == 0
        {
            Ok(())
        } else {
            Err(std::io::Error::last_os_error()
                .raw_os_error()
                .unwrap_or(libc::EIO))
        }
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        if unsafe { libc::linkat(parent_fd, from.as_ptr(), parent_fd, to.as_ptr(), 0) } != 0 {
            return Err(std::io::Error::last_os_error()
                .raw_os_error()
                .unwrap_or(libc::EIO));
        }
        if unsafe { libc::unlinkat(parent_fd, from.as_ptr(), 0) } != 0 {
            unsafe {
                let _ = libc::unlinkat(parent_fd, to.as_ptr(), 0);
            }
            return Err(std::io::Error::last_os_error()
                .raw_os_error()
                .unwrap_or(libc::EIO));
        }
        Ok(())
    }
}

fn same_identity(first: &libc::stat, second: &libc::stat) -> bool {
    let base = first.st_dev == second.st_dev
        && first.st_ino == second.st_ino
        && (first.st_mode & libc::S_IFMT) == (second.st_mode & libc::S_IFMT);
    #[cfg(target_os = "macos")]
    {
        base && first.st_birthtime == second.st_birthtime
            && first.st_birthtime_nsec == second.st_birthtime_nsec
    }
    #[cfg(not(target_os = "macos"))]
    {
        base
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::profile::{ProfileAuthKind, ProfileManager};
    use std::os::unix::fs::PermissionsExt;

    fn set_mtime(path: &Path, secs: i64) {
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
    fn denylist_excludes_auth_locks_policies_and_allows_shared_items() {
        for excluded in [
            ".credentials.json",
            ".credentials.json.tmp",
            ".claudock-credentials-123.tmp",
            ".claudock-refresh-abcdef01.json",
            ".claude.json",
            ".claude.json.backup",
            ".claude.json.backup.1700000000",
            ".claude.json.tmp.123",
            ".claude.json.lock",
            ".oauth_refresh.lock",
            ".storage-write.lock",
            ".device-keys.lock",
            "custom.lock",
            "policy-limits.json",
            "policy-limits.json.tmp",
            "remote-settings.json",
            "remote-settings.json.bak",
            "daemon-auth-abc",
            ".DS_Store",
            "",
            ".",
            "..",
        ] {
            assert!(
                is_excluded_from_workspace_sharing(excluded),
                "{excluded:?} MUST be excluded"
            );
        }

        for shared in [
            "projects",
            "sessions",
            "plans",
            "memory",
            "skills",
            "plugins",
            "history.jsonl",
            "settings.json",
            "settings.local.json",
            "CLAUDE.md",
            "keybindings.json",
            "shared-mcp",
            "mcp.json",
            ".omc",
            ".omc-config.json",
            "stats-cache.json",
            ".session-stats.json",
            "mcp-needs-auth-cache.json",
            "security_warnings_state_1.json",
            "chrome",
            "feedback",
            "my-custom-folder",
            "custom-config.yaml",
        ] {
            assert!(
                !is_excluded_from_workspace_sharing(shared),
                "{shared:?} MUST be shared"
            );
        }
    }

    #[test]
    fn shared_workspace_links_denylist_never_links_auth_and_rolls_back_cleanly() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path();
        fs::set_permissions(home, fs::Permissions::from_mode(0o700)).unwrap();
        let base = home.join("Library/Application Support/Claudock");
        fs::create_dir_all(&base).unwrap();
        fs::set_permissions(&base, fs::Permissions::from_mode(0o700)).unwrap();

        // Populate ~/.claude with shared items (including custom user entries) and denylisted auth/lock/policy files.
        let src = home.join(".claude");
        fs::create_dir_all(src.join("shared-mcp")).unwrap();
        fs::create_dir_all(src.join("custom-user-dir")).unwrap();
        fs::set_permissions(&src, fs::Permissions::from_mode(0o700)).unwrap();
        fs::write(src.join("CLAUDE.md"), "# instructions\n").unwrap();
        fs::write(src.join("keybindings.json"), "{}\n").unwrap();
        fs::write(src.join("custom-user-file.toml"), "ok = true\n").unwrap();
        fs::write(src.join("security_warnings_state_1.json"), "{}").unwrap();

        // Denylisted files that must NEVER be linked.
        for excluded in [
            ".credentials.json",
            ".claude.json",
            ".claude.json.backup.1",
            ".oauth_refresh.lock",
            ".claudock-refresh-01234567.json",
            "policy-limits.json",
            "remote-settings.json",
            "daemon-auth-token",
            ".DS_Store",
        ] {
            fs::write(src.join(excluded), "private").unwrap();
        }

        let id = Uuid::new_v4().to_string().to_uppercase();
        let acct_parent = base.join("accounts").join(&id);
        let mut ws = SharedProfileWorkspace::prepare(&acct_parent, home, false).unwrap();

        let claude_dir = acct_parent.join("claude");
        assert!(claude_dir.is_dir());
        for shared in [
            "projects",
            "memory",
            "plans",
            "sessions",
            "history.jsonl",
            "settings.json",
            "CLAUDE.md",
            "keybindings.json",
            "shared-mcp",
            "custom-user-dir",
            "custom-user-file.toml",
            "security_warnings_state_1.json",
        ] {
            assert_eq!(
                fs::read_link(claude_dir.join(shared)).unwrap(),
                src.join(shared),
                "{shared} should be symlinked to ~/.claude/{shared}"
            );
        }
        // Denylisted files MUST NOT be linked!
        for excluded in [
            ".credentials.json",
            ".claude.json",
            ".claude.json.backup.1",
            ".oauth_refresh.lock",
            ".claudock-refresh-01234567.json",
            "policy-limits.json",
            "remote-settings.json",
            "daemon-auth-token",
            ".DS_Store",
        ] {
            assert!(
                fs::symlink_metadata(claude_dir.join(excluded)).is_err(),
                "{excluded} must NEVER be linked"
            );
        }

        // Modify history.jsonl after prepare -> rollback must preserve user-written history.jsonl
        // while removing the newly-created account folder and unchanged settings.json!
        fs::write(src.join("history.jsonl"), "new entry\n").unwrap();
        ws.rollback();
        assert!(!acct_parent.exists());
        assert_eq!(
            fs::read_to_string(src.join("history.jsonl")).unwrap(),
            "new entry\n"
        );
        assert!(!src.join("settings.json").exists());
        // Pre-existing shared and auth files remain untouched.
        assert!(src.join("CLAUDE.md").exists());
        assert!(src.join("custom-user-file.toml").exists());
        assert!(src.join(".credentials.json").exists());
    }

    #[test]
    fn sync_all_merges_profiles_archives_conflicts_preserves_denylist_and_supports_dry_run() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path();
        fs::set_permissions(home, fs::Permissions::from_mode(0o700)).unwrap();

        let src = home.join(".claude");
        fs::create_dir_all(src.join("plans")).unwrap();
        fs::create_dir_all(src.join("projects").join("sample_a")).unwrap();
        fs::create_dir_all(src.join("shared-mcp")).unwrap();
        fs::set_permissions(&src, fs::Permissions::from_mode(0o700)).unwrap();
        fs::write(src.join("history.jsonl"), "{\"id\":1}\n{\"id\":2}\n").unwrap();
        fs::write(src.join("settings.json"), "{\"canonical\":true}\n").unwrap();
        fs::write(src.join("CLAUDE.md"), "# global\n").unwrap();
        fs::write(src.join("keybindings.json"), "{\"k\":1}\n").unwrap();
        fs::write(src.join("shared-mcp/config.json"), "{}\n").unwrap();
        fs::write(src.join("plans/default-only.md"), "default plan\n").unwrap();
        fs::write(src.join("plans/shared.md"), "older default plan\n").unwrap();
        set_mtime(&src.join("plans/shared.md"), 1_700_000_100);
        fs::write(
            src.join("projects").join("sample_a").join("sess.jsonl"),
            "short\n",
        )
        .unwrap();
        fs::write(src.join(".credentials.json"), r#"{"default":"cred"}"#).unwrap();
        fs::write(src.join("policy-limits.json"), "{}").unwrap();

        // Managed profile (`work`), imported profile (`legacy`), and Codex profile (`ops`).
        let work = ProfileManager::add("work", None, home).unwrap();
        let legacy_dir = home.join("legacy-claude");
        fs::create_dir_all(legacy_dir.join("plans")).unwrap();
        fs::create_dir_all(legacy_dir.join("projects").join("sample_a")).unwrap();
        fs::create_dir_all(legacy_dir.join("memory")).unwrap();
        fs::set_permissions(&legacy_dir, fs::Permissions::from_mode(0o700)).unwrap();
        fs::write(legacy_dir.join("history.jsonl"), "{\"id\":2}\n{\"id\":3}\n").unwrap();
        fs::write(legacy_dir.join("settings.json"), "{\"legacy\":true}\n").unwrap();
        fs::write(legacy_dir.join("plans/legacy-only.md"), "legacy plan\n").unwrap();
        fs::write(legacy_dir.join("plans/shared.md"), "newer legacy plan\n").unwrap();
        set_mtime(&legacy_dir.join("plans/shared.md"), 1_700_000_500);
        fs::write(
            legacy_dir
                .join("projects")
                .join("sample_a")
                .join("sess.jsonl"),
            "much longer session transcript line\n",
        )
        .unwrap();
        fs::write(legacy_dir.join("memory/mem1.md"), "remember this\n").unwrap();
        fs::write(legacy_dir.join(".credentials.json"), r#"{"legacy":"cred"}"#).unwrap();
        fs::write(legacy_dir.join(".claude.json.backup.1"), "{}").unwrap();
        fs::write(legacy_dir.join("remote-settings.json"), "{}").unwrap();
        fs::write(legacy_dir.join("daemon-auth-1"), "tok").unwrap();

        let legacy =
            ProfileManager::add("legacy", Some(legacy_dir.to_str().unwrap()), home).unwrap();
        let codex = ProfileManager::add_codex("ops", None, home).unwrap();
        assert_eq!(codex.auth_kind, ProfileAuthKind::Codex);
        fs::write(
            Path::new(&codex.config_directory).join("config.toml"),
            "model = \"x\"\n",
        )
        .unwrap();

        // Add a custom directory to ~/.claude AFTER `work` was created.
        fs::create_dir_all(src.join("added-custom-dir")).unwrap();
        fs::write(src.join("added-custom-dir/info.txt"), "hello\n").unwrap();

        let backup_dir = home.join("sync-backups");

        // 1. Dry-run makes ZERO filesystem changes while reporting exact planned work.
        let dry_opts = SharedWorkspaceSyncOptions {
            dry_run: true,
            sync_mcp_oauth: false,
            backup_dir: Some(backup_dir.clone()),
        };
        let dry_report = SharedProfileWorkspace::sync_all(home, &dry_opts).unwrap();
        assert!(dry_report.dry_run);
        assert_eq!(dry_report.profiles_scanned, 3); // default + legacy + work (NOT codex!)
        assert!(dry_report.links_created > 0);
        assert!(dry_report.entries_merged > 0);
        assert!(dry_report.backups_created >= 3); // settings.json + plans/shared.md + sess.jsonl
        assert!(!backup_dir.exists(), "dry-run must not create backup dir");
        assert!(
            !legacy_dir.join("plans").is_symlink(),
            "dry-run must not replace legacy plans dir"
        );
        assert!(
            !Path::new(&work.config_directory)
                .join("added-custom-dir")
                .exists(),
            "dry-run must not create new symlinks"
        );
        assert_eq!(
            fs::read_to_string(src.join("history.jsonl")).unwrap(),
            "{\"id\":1}\n{\"id\":2}\n"
        );

        // 2. Real sync merges cleanly and archives every displaced file.
        let live_opts = SharedWorkspaceSyncOptions {
            dry_run: false,
            sync_mcp_oauth: false,
            backup_dir: Some(backup_dir.clone()),
        };
        let report = SharedProfileWorkspace::sync_all(home, &live_opts).unwrap();
        assert!(!report.dry_run);
        assert_eq!(report.profiles_scanned, 3);
        assert!(
            report.warnings.is_empty(),
            "warnings: {:?}",
            report.warnings
        );
        assert!(report.backups_created >= 3);
        assert_eq!(
            report.backup_directory.as_deref(),
            Some(backup_dir.to_str().unwrap())
        );

        // History merged without losing or duplicating lines.
        assert_eq!(
            fs::read_to_string(src.join("history.jsonl")).unwrap(),
            "{\"id\":1}\n{\"id\":2}\n{\"id\":3}\n"
        );
        // Canonical settings.json preserved; legacy settings.json archived in backup_dir.
        assert_eq!(
            fs::read_to_string(src.join("settings.json")).unwrap(),
            "{\"canonical\":true}\n"
        );
        assert_eq!(
            fs::read_to_string(backup_dir.join("legacy/settings.json")).unwrap(),
            "{\"legacy\":true}\n"
        );
        // Plans merged: both unique files present, strictly newer shared.md adopted, older backed up.
        assert_eq!(
            fs::read_to_string(src.join("plans/default-only.md")).unwrap(),
            "default plan\n"
        );
        assert_eq!(
            fs::read_to_string(src.join("plans/legacy-only.md")).unwrap(),
            "legacy plan\n"
        );
        assert_eq!(
            fs::read_to_string(src.join("plans/shared.md")).unwrap(),
            "newer legacy plan\n"
        );
        assert_eq!(
            fs::read_to_string(backup_dir.join("legacy/plans/shared.md")).unwrap(),
            "older default plan\n"
        );
        // Larger .jsonl kept; smaller archived.
        assert_eq!(
            fs::read_to_string(src.join("projects").join("sample_a").join("sess.jsonl")).unwrap(),
            "much longer session transcript line\n"
        );
        assert_eq!(
            fs::read_to_string(
                backup_dir
                    .join("legacy")
                    .join("projects")
                    .join("sample_a")
                    .join("sess.jsonl")
            )
            .unwrap(),
            "short\n"
        );
        // Memory promoted and visible from both work and legacy!
        assert_eq!(
            fs::read_to_string(Path::new(&work.config_directory).join("memory/mem1.md")).unwrap(),
            "remember this\n"
        );
        assert_eq!(
            fs::read_to_string(Path::new(&legacy.config_directory).join("memory/mem1.md")).unwrap(),
            "remember this\n"
        );
        // Custom dir added later is now linked in BOTH work and legacy!
        assert_eq!(
            fs::read_link(Path::new(&work.config_directory).join("added-custom-dir")).unwrap(),
            src.join("added-custom-dir")
        );
        assert_eq!(
            fs::read_link(Path::new(&legacy.config_directory).join("added-custom-dir")).unwrap(),
            src.join("added-custom-dir")
        );
        // Denylisted files in legacy stayed private & untouched!
        for priv_file in [
            ".credentials.json",
            ".claude.json.backup.1",
            "remote-settings.json",
            "daemon-auth-1",
        ] {
            let p = legacy_dir.join(priv_file);
            assert!(
                fs::symlink_metadata(&p).unwrap().file_type().is_file(),
                "{priv_file} must remain a regular local file"
            );
        }
        assert_eq!(
            fs::read_to_string(legacy_dir.join(".credentials.json")).unwrap(),
            r#"{"legacy":"cred"}"#
        );
        // Codex profile completely untouched!
        assert!(
            !Path::new(&codex.config_directory).join("projects").exists(),
            "codex profile must never be symlinked"
        );

        // 3. Re-running sync_all is idempotent!
        let again = SharedProfileWorkspace::sync_all(home, &live_opts).unwrap();
        assert_eq!(again.links_created, 0);
        assert_eq!(again.entries_merged, 0);
        assert_eq!(again.backups_created, 0);
        assert_eq!(again.claude_json_updated, 0);
        assert_eq!(again.mcp_oauth_updated, 0);
    }

    #[test]
    fn sync_all_skips_symlinked_config_dir_and_preserves_malformed_claude_json() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path();
        fs::set_permissions(home, fs::Permissions::from_mode(0o700)).unwrap();

        let real_target = home.join("real-target");
        fs::create_dir_all(&real_target).unwrap();
        fs::set_permissions(&real_target, fs::Permissions::from_mode(0o700)).unwrap();
        fs::write(real_target.join("keep.txt"), "untouched\n").unwrap();

        let sym_cfg = home.join("symlinked-cfg");
        std::os::unix::fs::symlink(&real_target, &sym_cfg).unwrap();

        let alpha = ProfileManager::add("alpha", None, home).unwrap();
        let _sym_prof = ProfileManager::add("sym", Some(sym_cfg.to_str().unwrap()), home).unwrap();

        // Write malformed .claude.json in alpha and valid shared .claude.json in ~/.claude.json.
        let bad_json = "{not valid json!!!";
        fs::write(
            Path::new(&alpha.config_directory).join(".claude.json"),
            bad_json,
        )
        .unwrap();
        fs::write(home.join(".claude.json"), r#"{"theme":"dark"}"#).unwrap();

        let report = SharedProfileWorkspace::sync_all(
            home,
            &SharedWorkspaceSyncOptions {
                dry_run: false,
                sync_mcp_oauth: false,
                backup_dir: None,
            },
        )
        .unwrap();

        assert!(
            report
                .warnings
                .iter()
                .any(|w| w.contains("symlinked config directory")),
            "expected symlinked config dir warning, got {:?}",
            report.warnings
        );
        assert!(
            report.warnings.iter().any(|w| w.contains("malformed JSON")),
            "expected malformed JSON warning, got {:?}",
            report.warnings
        );
        // Real target of symlinked configDir MUST NOT have symlinks created inside it!
        assert!(!real_target.join("projects").exists());
        assert_eq!(
            fs::read_to_string(real_target.join("keep.txt")).unwrap(),
            "untouched\n"
        );
        // Malformed .claude.json MUST NOT be overwritten or corrupted!
        assert_eq!(
            fs::read_to_string(Path::new(&alpha.config_directory).join(".claude.json")).unwrap(),
            bad_json
        );
    }
}
