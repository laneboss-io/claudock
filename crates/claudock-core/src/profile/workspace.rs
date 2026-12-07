use super::ManagementError;
use crate::MonitorError;
use crate::secrets::is_control_or_format;
use serde_json::Value;
use std::ffi::CString;
use std::fs;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::io::RawFd;
use std::path::{Path, PathBuf};
use uuid::Uuid;

pub const REQUIRED_DIRECTORIES: &[&str] = &[
    "projects", "plugins", "skills", "agents", "commands", "hooks",
];
pub const REQUIRED_NAMES: &[&str] = &[
    "projects",
    "plugins",
    "skills",
    "agents",
    "commands",
    "hooks",
    "history.jsonl",
    "settings.json",
];
pub const COMMON_NAMES: &[&str] = &[
    "settings.json",
    "settings.local.json",
    "CLAUDE.md",
    "plugins",
    "skills",
    "agents",
    "commands",
    "hooks",
    "plans",
    "tasks",
    "teams",
    "sessions",
    "session-env",
    "ide",
    "image-cache",
    "paste-cache",
    "file-history",
    "cache",
    "security",
    "shell-snapshots",
    "backups",
    "debug",
    "downloads",
    "feedback-bundles",
    "jobs",
    "hud",
    ".omc",
    ".omc-config.json",
    ".last-cleanup",
    ".caveman-active",
    "daemon",
];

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
        let retained = unsafe { libc::dup(parent) };
        if retained < 0 {
            return Err(ManagementError::IoFailure);
        }
        unsafe {
            libc::fcntl(retained, libc::F_SETFD, libc::FD_CLOEXEC);
        }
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
            for name in REQUIRED_NAMES {
                let link_path = account_dir.join(name);
                let expected_target = source_dir.join(name);
                let Ok(actual_target) = fs::read_link(&link_path) else {
                    return Err(ManagementError::ConcurrentChange);
                };
                if actual_target != expected_target {
                    return Err(ManagementError::ConcurrentChange);
                }
                let expected_type = if REQUIRED_DIRECTORIES.contains(name) {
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
        for entry in self.entries.drain(..) {
            unsafe {
                libc::close(entry.parent);
            }
        }
    }

    pub fn rollback(&mut self) {
        for entry in self.entries.drain(..).rev() {
            entry.remove_if_unchanged();
            unsafe {
                libc::close(entry.parent);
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
    /// Prepares `<registry>/accounts/<UUID>/claude` (mode `0700`) and links allowlisted shared
    /// resources to `<home>/.claude`, or prepares `<registry>/accounts/<UUID>/codex` for Codex.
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

            for name in REQUIRED_DIRECTORIES {
                let fd = ensure_dir(source_fd, name, &mut prepared, true, true)?;
                unsafe {
                    libc::close(fd);
                }
            }
            ensure_shared_file(source_fd, "history.jsonl", b"", &mut prepared)?;
            ensure_shared_file(source_fd, "settings.json", b"{}\n", &mut prepared)?;

            let mut names: Vec<String> = REQUIRED_NAMES.iter().map(|s| (*s).to_owned()).collect();
            for name in COMMON_NAMES {
                if !REQUIRED_NAMES.contains(name) && entry_exists(source_fd, name) {
                    names.push((*name).to_owned());
                }
            }
            let mut warning_files: Vec<String> = fs::read_dir(&source_url)
                .map_err(|_| ManagementError::IoFailure)?
                .filter_map(|e| e.ok())
                .map(|e| e.file_name().to_string_lossy().into_owned())
                .filter(|n| n.starts_with("security_warnings_state_") && n.ends_with(".json"))
                .collect();
            warning_files.sort();
            for name in warning_files {
                if !names.contains(&name) {
                    names.push(name);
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
    #[cfg(not(target_os = "macos"))]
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
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn shared_workspace_links_allowlist_never_links_auth_and_rolls_back_cleanly() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path();
        fs::set_permissions(home, fs::Permissions::from_mode(0o700)).unwrap();
        let base = home.join("Library/Application Support/Claudock");
        fs::create_dir_all(&base).unwrap();
        fs::set_permissions(&base, fs::Permissions::from_mode(0o700)).unwrap();

        // Populate ~/.claude with a shared item and an auth file that must NEVER be linked.
        let src = home.join(".claude");
        fs::create_dir_all(&src).unwrap();
        fs::set_permissions(&src, fs::Permissions::from_mode(0o700)).unwrap();
        fs::write(src.join("CLAUDE.md"), "# instructions\n").unwrap();
        fs::write(src.join(".credentials.json"), r#"{"secret":"nope"}"#).unwrap();
        fs::write(src.join(".claude.json"), r#"{"auth":"nope"}"#).unwrap();
        fs::write(src.join("security_warnings_state_1.json"), "{}").unwrap();

        let id = Uuid::new_v4().to_string().to_uppercase();
        let acct_parent = base.join("accounts").join(&id);
        let mut ws = SharedProfileWorkspace::prepare(&acct_parent, home, false).unwrap();

        let claude_dir = acct_parent.join("claude");
        assert!(claude_dir.is_dir());
        assert_eq!(
            fs::read_link(claude_dir.join("projects")).unwrap(),
            src.join("projects")
        );
        assert_eq!(
            fs::read_link(claude_dir.join("history.jsonl")).unwrap(),
            src.join("history.jsonl")
        );
        assert_eq!(
            fs::read_link(claude_dir.join("settings.json")).unwrap(),
            src.join("settings.json")
        );
        assert_eq!(
            fs::read_link(claude_dir.join("CLAUDE.md")).unwrap(),
            src.join("CLAUDE.md")
        );
        assert_eq!(
            fs::read_link(claude_dir.join("security_warnings_state_1.json")).unwrap(),
            src.join("security_warnings_state_1.json")
        );
        // Auth files MUST NOT be linked!
        assert!(!claude_dir.join(".credentials.json").exists());
        assert!(!claude_dir.join(".claude.json").exists());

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
        // Pre-existing CLAUDE.md and auth files remain untouched.
        assert!(src.join("CLAUDE.md").exists());
        assert!(src.join(".credentials.json").exists());
    }
}
