use crate::profile::{ManagementError, ProfileStore};
use crate::secrets::is_control_or_format;
use crate::shell_quote;
use fs2::FileExt;
use regex::Regex;
use serde::{Deserialize, Serialize};
use std::env;
use std::ffi::CString;
use std::fmt;
use std::fs::{self, OpenOptions};
use std::io::{Read, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use uuid::Uuid;

const START_MARKER: &str = "# >>> Claudock shell integration >>>";
const END_MARKER: &str = "# <<< Claudock shell integration <<<";
const BLOCK: &str = "# >>> Claudock shell integration >>>\n[[ -r \"$HOME/.config/claudock/init.zsh\" ]] && source \"$HOME/.config/claudock/init.zsh\"\n# <<< Claudock shell integration <<<\n";
const MAX_SHELL_FILE_BYTES: u64 = 2_097_152;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ShellIntegrationError {
    InvalidExecutable,
    UnsupportedShellFile,
    UnsupportedConfigDirectory,
    CustomZdotdir,
    ModifiedFiles,
    ConcurrentChange,
    Busy,
    IoFailure,
}

impl ShellIntegrationError {
    pub fn code(&self) -> &'static str {
        match self {
            Self::InvalidExecutable => "invalid_executable",
            Self::UnsupportedShellFile => "unsupported_shell_file",
            Self::UnsupportedConfigDirectory => "unsupported_config_directory",
            Self::CustomZdotdir => "custom_zdotdir",
            Self::ModifiedFiles => "modified_files",
            Self::ConcurrentChange => "concurrent_change",
            Self::Busy => "busy",
            Self::IoFailure => "io_failure",
        }
    }
}

impl fmt::Display for ShellIntegrationError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidExecutable => f.write_str(
                "Choose an installed Claudock executable with an absolute path. Paths cannot contain control characters.",
            ),
            Self::UnsupportedShellFile => f.write_str(
                "Claudock cannot automatically edit a linked or nonregular .zshrc. Add the shell integration manually in your dotfiles, or use Claudock without shell integration.",
            ),
            Self::UnsupportedConfigDirectory => f.write_str(
                "Claudock's .config and .config/claudock folders must be ordinary directories to manage shell integration safely.",
            ),
            Self::CustomZdotdir => f.write_str(
                "Your shell declares ZDOTDIR, which can change its startup folder. Add the Claudock command to your own shell configuration manually, or use Claudock without shell integration.",
            ),
            Self::ModifiedFiles => f.write_str(
                "Claudock's shell integration was edited or is incomplete. Restore the marked block and managed files before changing it. Your shell settings have not been replaced.",
            ),
            Self::ConcurrentChange => {
                f.write_str("Your shell settings changed while saving. Refresh and try again.")
            }
            Self::Busy => f.write_str(
                "Another Claudock shell integration update is in progress. Try again in a moment.",
            ),
            Self::IoFailure => f.write_str(
                "Claudock could not save shell integration. Check that your home and configuration folders are writable.",
            ),
        }
    }
}

impl std::error::Error for ShellIntegrationError {}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct IntegrationState {
    #[serde(rename = "cliPath")]
    cli_path: String,
    version: u32,
}

struct ShellPaths {
    home: PathBuf,
    config: PathBuf,
    base: PathBuf,
}

impl ShellPaths {
    fn new(home: &Path) -> Result<Self, ShellIntegrationError> {
        let raw = home.to_string_lossy();
        if !valid_shell_path(&raw) {
            return Err(ShellIntegrationError::UnsupportedConfigDirectory);
        }
        let resolved = fs::canonicalize(home).unwrap_or_else(|_| home.to_path_buf());
        let config = resolved.join(".config");
        let base = config.join("claudock");
        Ok(Self {
            home: resolved,
            config,
            base,
        })
    }

    fn shell(&self) -> PathBuf {
        self.home.join(".zshrc")
    }

    fn script(&self) -> PathBuf {
        self.base.join("init.zsh")
    }

    fn registry(&self) -> PathBuf {
        self.base.join("integration.json")
    }

    fn validate_directories(&self) -> Result<(), ShellIntegrationError> {
        for dir in [&self.home, &self.config, &self.base] {
            match fs::symlink_metadata(dir) {
                Ok(meta) => {
                    if !meta.file_type().is_dir() {
                        return Err(ShellIntegrationError::UnsupportedConfigDirectory);
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                    if dir == &self.home {
                        return Err(ShellIntegrationError::UnsupportedConfigDirectory);
                    }
                }
                Err(_) => return Err(ShellIntegrationError::IoFailure),
            }
        }
        Ok(())
    }

    fn prepare(&self) -> Result<(), ShellIntegrationError> {
        self.validate_directories()?;
        for dir in [&self.config, &self.base] {
            match fs::create_dir(dir) {
                Ok(()) => {
                    let _ = fs::set_permissions(dir, fs::Permissions::from_mode(0o700));
                }
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
                Err(_) => return Err(ShellIntegrationError::IoFailure),
            }
            self.validate_directories()?;
        }
        Ok(())
    }
}

#[derive(Clone)]
struct FileSnapshot {
    path: PathBuf,
    data: Option<Vec<u8>>,
    permissions: u32,
}

impl FileSnapshot {
    fn take(path: PathBuf, is_shell: bool) -> Result<Self, ShellIntegrationError> {
        let err = if is_shell {
            ShellIntegrationError::UnsupportedShellFile
        } else {
            ShellIntegrationError::ModifiedFiles
        };
        let file = match OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC)
            .open(&path)
        {
            Ok(f) => f,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                // Dangling symlink is an existing entry, not an absent file.
                if fs::symlink_metadata(&path).is_ok() {
                    return Err(err);
                }
                return Ok(Self {
                    path,
                    data: None,
                    permissions: 0o600,
                });
            }
            Err(_) => return Err(err),
        };
        let meta = file.metadata().map_err(|_| err.clone())?;
        if !meta.is_file() || meta.nlink() != 1 || meta.len() > MAX_SHELL_FILE_BYTES {
            return Err(err);
        }
        let permissions = meta.permissions().mode() & 0o777;
        let mut data = Vec::with_capacity((meta.len() as usize).min(65_536));
        file.take(MAX_SHELL_FILE_BYTES + 1)
            .read_to_end(&mut data)
            .map_err(|_| err.clone())?;
        if data.len() as u64 > MAX_SHELL_FILE_BYTES {
            return Err(err);
        }
        Ok(Self {
            path,
            data: Some(data),
            permissions,
        })
    }

    fn unchanged(&self) -> bool {
        let is_shell = self.path.file_name().is_some_and(|n| n == ".zshrc");
        match Self::take(self.path.clone(), is_shell) {
            Ok(cur) => cur.data == self.data && cur.permissions == self.permissions,
            Err(_) => false,
        }
    }
}

struct Installation {
    state: Option<IntegrationState>,
    registry: FileSnapshot,
    script: FileSnapshot,
    shell: FileSnapshot,
    shell_text: String,
    block_range: Option<std::ops::Range<usize>>,
}

pub struct ShellIntegration;

impl ShellIntegration {
    /// Returns false without creating files when integration has never been enabled.
    /// Returns Err if ownership records, init script, or startup markers disagree.
    pub fn status(home: impl AsRef<Path>) -> Result<bool, ShellIntegrationError> {
        let paths = ShellPaths::new(home.as_ref())?;
        paths.validate_directories()?;
        Ok(read_installation(&paths)?.state.is_some())
    }

    /// Explicitly opts into shell integration or refreshes `cli_path` / upgrades to v4.
    pub fn enable(cli_path: &str, home: impl AsRef<Path>) -> Result<(), ShellIntegrationError> {
        if !valid_shell_path(cli_path) || !is_executable_non_dir(cli_path) {
            return Err(ShellIntegrationError::InvalidExecutable);
        }
        let paths = ShellPaths::new(home.as_ref())?;
        if declares_zdotdir(&paths.home.join(".zshenv"))? {
            return Err(ShellIntegrationError::CustomZdotdir);
        }
        let cli_owned = cli_path.to_owned();
        mutate(home.as_ref(), true, |_paths, previous| {
            let state = IntegrationState {
                version: 4,
                cli_path: cli_owned.clone(),
            };
            let state_data = encode_state(&state)?;
            let mut shell = previous.shell_text.clone();
            if previous.state.is_none() {
                if !shell.is_empty() && !shell.ends_with('\n') {
                    shell.push('\n');
                }
                shell.push_str(BLOCK);
            }
            Ok(vec![
                (
                    previous.script.clone(),
                    Some(render_v4(&state.cli_path).into_bytes()),
                ),
                (previous.registry.clone(), Some(state_data)),
                (previous.shell.clone(), Some(shell.into_bytes())),
            ])
        })
    }

    /// Upgrades an existing, exactly owned v1/v2/v3 adapter to v4 without altering `cli_path`
    /// or opting an unintegrated user into shell changes.
    pub fn upgrade_if_enabled(home: impl AsRef<Path>) -> Result<bool, ShellIntegrationError> {
        let paths = ShellPaths::new(home.as_ref())?;
        let mut has_managed_files = false;
        for file in [paths.registry(), paths.script()] {
            match fs::symlink_metadata(&file) {
                Ok(_) => has_managed_files = true,
                Err(e)
                    if e.kind() == std::io::ErrorKind::NotFound
                        || e.raw_os_error() == Some(libc::ENOTDIR) => {}
                Err(_) => return Err(ShellIntegrationError::IoFailure),
            }
        }
        if !has_managed_files {
            return Ok(false);
        }
        paths.validate_directories()?;
        let Some(version) = read_installation(&paths)?.state.map(|s| s.version) else {
            return Ok(false);
        };
        if version >= 4 {
            return Ok(false);
        }
        let mut upgraded = false;
        mutate(home.as_ref(), false, |_paths, previous| {
            let Some(saved) = &previous.state else {
                return Ok(Vec::new());
            };
            if saved.version >= 4 {
                return Ok(Vec::new());
            }
            let state = IntegrationState {
                version: 4,
                cli_path: saved.cli_path.clone(),
            };
            let state_data = encode_state(&state)?;
            upgraded = true;
            Ok(vec![
                (
                    previous.script.clone(),
                    Some(render_v4(&state.cli_path).into_bytes()),
                ),
                (previous.registry.clone(), Some(state_data)),
            ])
        })?;
        Ok(upgraded)
    }

    /// Removes only validated Claudock content; user wrappers and account data remain untouched.
    pub fn disable(home: impl AsRef<Path>) -> Result<(), ShellIntegrationError> {
        let paths = ShellPaths::new(home.as_ref())?;
        paths.validate_directories()?;
        if read_installation(&paths)?.state.is_none() {
            return Ok(());
        }
        mutate(home.as_ref(), true, |_paths, previous| {
            let (Some(_), Some(range)) = (&previous.state, &previous.block_range) else {
                return Ok(Vec::new());
            };
            let mut shell = previous.shell_text.clone();
            shell.replace_range(range.clone(), "");
            Ok(vec![
                (previous.shell.clone(), Some(shell.into_bytes())),
                (previous.script.clone(), None),
                (previous.registry.clone(), None),
            ])
        })
    }

    /// Fast read-only emitter for zsh hooks: no lock, no discovery, no network.
    pub fn profile_names(home: impl AsRef<Path>) -> Result<Vec<String>, ManagementError> {
        ProfileStore::shell_profile_names(home)
    }

    pub fn render_v1(cli_path: &str) -> String {
        render_v1(cli_path)
    }

    pub fn render_v2(cli_path: &str) -> String {
        render_v2(cli_path)
    }

    pub fn render_v3(cli_path: &str) -> String {
        render_v3(cli_path)
    }

    pub fn render_v4(cli_path: &str) -> String {
        render_v4(cli_path)
    }
}

fn read_installation(paths: &ShellPaths) -> Result<Installation, ShellIntegrationError> {
    let registry = FileSnapshot::take(paths.registry(), false)?;
    let script = FileSnapshot::take(paths.script(), false)?;
    let shell = FileSnapshot::take(paths.shell(), true)?;
    let shell_text = String::from_utf8(shell.data.clone().unwrap_or_default())
        .map_err(|_| ShellIntegrationError::UnsupportedShellFile)?;
    let block_range = managed_range(&shell_text)?;

    let state = if registry.data.is_none() && script.data.is_none() && block_range.is_none() {
        None
    } else {
        let reg_bytes = registry
            .data
            .as_deref()
            .ok_or(ShellIntegrationError::ModifiedFiles)?;
        let saved: IntegrationState =
            serde_json::from_slice(reg_bytes).map_err(|_| ShellIntegrationError::ModifiedFiles)?;
        if !(1..=4).contains(&saved.version)
            || !valid_shell_path(&saved.cli_path)
            || block_range.is_none()
            || !is_owned_script(script.data.as_deref(), &saved)
        {
            return Err(ShellIntegrationError::ModifiedFiles);
        }
        Some(saved)
    };

    Ok(Installation {
        state,
        registry,
        script,
        shell,
        shell_text,
        block_range,
    })
}

fn managed_range(shell: &str) -> Result<Option<std::ops::Range<usize>>, ShellIntegrationError> {
    let starts = shell.matches(START_MARKER).count();
    let ends = shell.matches(END_MARKER).count();
    if starts == 0 && ends == 0 {
        return Ok(None);
    }
    if starts != 1 || ends != 1 {
        return Err(ShellIntegrationError::ModifiedFiles);
    }
    let Some(idx) = shell.find(BLOCK) else {
        return Err(ShellIntegrationError::ModifiedFiles);
    };
    if idx > 0 && shell.as_bytes()[idx - 1] != b'\n' {
        return Err(ShellIntegrationError::ModifiedFiles);
    }
    Ok(Some(idx..idx + BLOCK.len()))
}

fn is_owned_script(data: Option<&[u8]>, state: &IntegrationState) -> bool {
    let Some(bytes) = data else {
        return false;
    };
    let expected = match state.version {
        1 => render_v1(&state.cli_path),
        2 => render_v2(&state.cli_path),
        3 => render_v3(&state.cli_path),
        4 => render_v4(&state.cli_path),
        _ => return false,
    };
    if bytes == expected.as_bytes() {
        return true;
    }
    // Also recognize Go CLI's v4 template variant (which supports both claude-* and codex-*).
    if state.version == 4 {
        let go_v4 = render_v4_go(&state.cli_path);
        if bytes == go_v4.as_bytes() {
            return true;
        }
    }
    false
}

fn encode_state(state: &IntegrationState) -> Result<Vec<u8>, ShellIntegrationError> {
    let val = serde_json::to_value(state).map_err(|_| ShellIntegrationError::IoFailure)?;
    let mut bytes =
        serde_json::to_vec_pretty(&val).map_err(|_| ShellIntegrationError::IoFailure)?;
    bytes.push(b'\n');
    Ok(bytes)
}

fn mutate<F>(
    home: &Path,
    check_shell_location: bool,
    operation: F,
) -> Result<(), ShellIntegrationError>
where
    F: FnOnce(
        &ShellPaths,
        &Installation,
    ) -> Result<Vec<(FileSnapshot, Option<Vec<u8>>)>, ShellIntegrationError>,
{
    let paths = ShellPaths::new(home)?;
    if check_shell_location
        && let Ok(zdotdir) = env::var("ZDOTDIR")
        && !zdotdir.is_empty()
    {
        let resolved_zdot = fs::canonicalize(&zdotdir).unwrap_or_else(|_| PathBuf::from(&zdotdir));
        if resolved_zdot != paths.home {
            return Err(ShellIntegrationError::CustomZdotdir);
        }
    }
    paths.prepare()?;
    let lock_path = paths.base.join(".shell-integration-lock");
    let lock = OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC)
        .open(&lock_path)
        .map_err(|_| ShellIntegrationError::IoFailure)?;
    let lock_meta = lock
        .metadata()
        .map_err(|_| ShellIntegrationError::ModifiedFiles)?;
    if !lock_meta.is_file() || lock_meta.nlink() != 1 {
        return Err(ShellIntegrationError::ModifiedFiles);
    }
    if FileExt::try_lock_exclusive(&lock).is_err() {
        return Err(ShellIntegrationError::Busy);
    }

    let outcome = (|| -> Result<(), ShellIntegrationError> {
        paths.validate_directories()?;
        let previous = read_installation(&paths)?;
        let raw_changes = operation(&paths, &previous)?;
        let changes: Vec<(FileSnapshot, Option<Vec<u8>>)> = raw_changes
            .into_iter()
            .filter(|(snap, content)| snap.data != *content)
            .collect();
        if !previous.shell.unchanged()
            || !previous.registry.unchanged()
            || !previous.script.unchanged()
        {
            return Err(ShellIntegrationError::ConcurrentChange);
        }
        if changes.iter().any(|(snap, _)| snap.path == paths.shell())
            && let Some(ref old_shell) = previous.shell.data
        {
            let backup = paths.home.join(format!(
                ".zshrc.claudock-backup-{}",
                Uuid::new_v4().to_string().to_uppercase()
            ));
            atomic_write(old_shell, &backup, 0o600)?;
        }

        let mut written: Vec<(FileSnapshot, Option<Vec<u8>>)> = Vec::new();
        for (snap, content) in changes {
            let apply_res = (|| -> Result<(), ShellIntegrationError> {
                paths.validate_directories()?;
                if !snap.unchanged() {
                    return Err(ShellIntegrationError::ConcurrentChange);
                }
                if let Some(ref bytes) = content {
                    let perms = if snap.path == paths.shell() {
                        snap.permissions
                    } else {
                        0o600
                    };
                    atomic_write(bytes, &snap.path, perms)?;
                } else {
                    fs::remove_file(&snap.path).map_err(|_| ShellIntegrationError::IoFailure)?;
                }
                Ok(())
            })();
            match apply_res {
                Ok(()) => written.push((snap, content)),
                Err(err) => {
                    // Roll back only bytes still matching what we wrote.
                    for (prev_snap, our_data) in written.into_iter().rev() {
                        if paths.validate_directories().is_err() {
                            continue;
                        }
                        let is_shell = prev_snap.path == paths.shell();
                        let Ok(cur) = FileSnapshot::take(prev_snap.path.clone(), is_shell) else {
                            continue;
                        };
                        if cur.data != our_data {
                            continue;
                        }
                        if let Some(ref old_bytes) = prev_snap.data {
                            let _ = atomic_write(old_bytes, &prev_snap.path, prev_snap.permissions);
                        } else {
                            let _ = fs::remove_file(&prev_snap.path);
                        }
                    }
                    return Err(err);
                }
            }
        }
        Ok(())
    })();

    let _ = FileExt::unlock(&lock);
    outcome
}

fn atomic_write(data: &[u8], dest: &Path, permissions: u32) -> Result<(), ShellIntegrationError> {
    let parent = dest.parent().ok_or(ShellIntegrationError::IoFailure)?;
    let tmp = parent.join(format!(".claudock-{}.tmp", Uuid::new_v4()));
    let mut file = OpenOptions::new()
        .create_new(true)
        .write(true)
        .mode(permissions)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(&tmp)
        .map_err(|_| ShellIntegrationError::IoFailure)?;
    let write_ok = (|| -> std::io::Result<()> {
        file.write_all(data)?;
        file.set_permissions(fs::Permissions::from_mode(permissions))?;
        file.sync_all()?;
        Ok(())
    })();
    drop(file);
    if write_ok.is_err() {
        let _ = fs::remove_file(&tmp);
        return Err(ShellIntegrationError::IoFailure);
    }
    if fs::rename(&tmp, dest).is_err() {
        let _ = fs::remove_file(&tmp);
        return Err(ShellIntegrationError::IoFailure);
    }
    Ok(())
}

fn declares_zdotdir(zshenv: &Path) -> Result<bool, ShellIntegrationError> {
    let meta = match fs::metadata(zshenv) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(_) => return Err(ShellIntegrationError::CustomZdotdir),
    };
    if !meta.is_file() || meta.len() > MAX_SHELL_FILE_BYTES {
        return Err(ShellIntegrationError::CustomZdotdir);
    }
    let data = fs::read(zshenv).map_err(|_| ShellIntegrationError::CustomZdotdir)?;
    if data.len() as u64 > MAX_SHELL_FILE_BYTES {
        return Err(ShellIntegrationError::CustomZdotdir);
    }
    let content = String::from_utf8(data).map_err(|_| ShellIntegrationError::CustomZdotdir)?;

    let mut stripped_lines = Vec::new();
    for line in content.split('\n') {
        let mut out = String::new();
        let mut single = false;
        let mut double = false;
        let mut escaped = false;
        for ch in line.chars() {
            if escaped {
                out.push(ch);
                escaped = false;
                continue;
            }
            if ch == '\\' && !single {
                out.push(ch);
                escaped = true;
                continue;
            }
            if ch == '\'' && !double {
                single = !single;
            }
            if ch == '"' && !single {
                double = !double;
            }
            if ch == '#' && !single && !double {
                break;
            }
            out.push(ch);
        }
        stripped_lines.push(out);
    }
    let code = stripped_lines.join("\n");

    static ASSIGN_RE: OnceLock<Regex> = OnceLock::new();
    static DECL_RE: OnceLock<Regex> = OnceLock::new();
    let assign_re =
        ASSIGN_RE.get_or_init(|| Regex::new(r"(?:^|[;\s])ZDOTDIR\s*=").expect("valid regex"));
    let decl_re = DECL_RE.get_or_init(|| {
        Regex::new(
            r"(?:^|[;\s])(?:export|typeset|readonly)\s+(?:-[A-Za-z]+\s+)*ZDOTDIR(?:[;\s=]|$)",
        )
        .expect("valid regex")
    });
    Ok(assign_re.is_match(&code) || decl_re.is_match(&code))
}

fn valid_shell_path(path: &str) -> bool {
    path.starts_with('/') && !path.chars().any(is_control_or_format)
}

fn is_executable_non_dir(path: &str) -> bool {
    let Ok(meta) = fs::metadata(path) else {
        return false;
    };
    if meta.is_dir() {
        return false;
    }
    let Ok(cpath) = CString::new(Path::new(path).as_os_str().as_bytes()) else {
        return false;
    };
    unsafe { libc::access(cpath.as_ptr(), libc::X_OK) == 0 }
}

// ---------------------------------------------------------------------------
// Exact v1–v4 zsh renderers (`Sources/UsageCore/ShellIntegration.swift`)
// ---------------------------------------------------------------------------

fn render_v1(cli_path: &str) -> String {
    let cli = shell_quote(cli_path);
    format!(
        "# Managed by Claudock. Change shell integration in Claudock Settings.\n\
# Profiles and credentials are managed separately from this shell entry point.\n\
function claudock() {{\n\
  command {cli} \"$@\"\n\
}}\n"
    )
}

fn render_v2(cli_path: &str) -> String {
    let cli = shell_quote(cli_path);
    let prefix = shell_quote(&format!("command {cli} run "));
    format!(
        r#"# Managed by Claudock. Change shell integration in Claudock Settings.
# Adapter v2: profile shortcuts follow the registry without editing .zshrc.
function claudock() {{
  command {cli} "$@"
}}

function _claudock_sync_profiles() {{
  emulate -L zsh
  setopt no_aliases
  local _claudock_output
  _claudock_output=$(command {cli} shell profile-names 2>/dev/null) || return 0
  local -a _claudock_lines _claudock_names
  _claudock_lines=("${{(@f)_claudock_output}}")
  [[ "${{_claudock_lines[1]-}}" == 'claudock-profile-names-v1' ]] || return 0
  _claudock_names=("${{_claudock_lines[@]:1}}")
  (( ${{#_claudock_names}} <= 1000 )) || return 0
  local -A _claudock_seen
  local _claudock_name _claudock_suffix
  # Validate the entire data batch before changing any existing shortcut.
  for _claudock_name in "${{_claudock_names[@]}}"; do
    [[ "$_claudock_name" == claude-* ]] || return 0
    _claudock_suffix=${{_claudock_name#claude-}}
    (( ${{#_claudock_suffix}} >= 1 && ${{#_claudock_suffix}} <= 40 )) || return 0
    [[ "$_claudock_suffix" != *[^A-Za-z0-9_-]* ]] || return 0
    (( ! ${{+_claudock_seen[$_claudock_name]}} )) || return 0
    _claudock_seen[$_claudock_name]=1
  done
  # Forget user replacements; remove only exact bodies installed by us.
  for _claudock_name in "${{(@k)_claudock_profile_bodies}}"; do
    if [[ "${{functions[$_claudock_name]-}}" != "${{_claudock_profile_bodies[$_claudock_name]}}" ]]; then
      unset "_claudock_profile_bodies[$_claudock_name]"
    elif (( ! ${{+_claudock_seen[$_claudock_name]}} )); then
      builtin unfunction "$_claudock_name"
      unset "_claudock_profile_bodies[$_claudock_name]"
    fi
  done
  local _claudock_prefix={prefix}
  for _claudock_name in "${{_claudock_names[@]}}"; do
    if (( ! ${{+_claudock_profile_bodies[$_claudock_name]}} )) && builtin whence -w -- "$_claudock_name" >/dev/null 2>&1; then
      continue
    fi
    # The selector is validated data. The fixed body uses no eval and
    # forwards every argument literally through the CLI's -- separator.
    functions[$_claudock_name]="${{_claudock_prefix}}'${{_claudock_name}}' -- \"\$@\""
    _claudock_profile_bodies[$_claudock_name]="${{functions[$_claudock_name]}}"
  done
  return 0
}}

() {{
  emulate -L zsh
  setopt no_aliases
  typeset -gA _claudock_profile_bodies
  autoload -Uz add-zsh-hook
  add-zsh-hook precmd _claudock_sync_profiles
  add-zsh-hook preexec _claudock_sync_profiles
  _claudock_sync_profiles
}}
"#
    )
}

fn render_v3(cli_path: &str) -> String {
    let cli = shell_quote(cli_path);
    let prefix = shell_quote(&format!("command {cli} run "));
    let auto_body = shell_quote(&format!("command {cli} auto -- \"$@\""));
    format!(
        r#"# Managed by Claudock. Change shell integration in Claudock Settings.
# Adapter v3: managed profile shortcuts and the optional claude-auto command.
function claudock() {{
  command {cli} "$@"
}}

function _claudock_sync_profiles() {{
  emulate -L zsh
  setopt no_aliases
  local _claudock_output
  _claudock_output=$(command {cli} shell profile-names 2>/dev/null) || return 0
  local -a _claudock_lines _claudock_names
  _claudock_lines=("${{(@f)_claudock_output}}")
  [[ "${{_claudock_lines[1]-}}" == 'claudock-profile-names-v1' ]] || return 0
  _claudock_names=("${{_claudock_lines[@]:1}}")
  (( ${{#_claudock_names}} <= 1000 )) || return 0
  local -A _claudock_seen
  local _claudock_name _claudock_suffix
  # Validate the entire data batch before changing any existing shortcut.
  for _claudock_name in "${{_claudock_names[@]}}"; do
    [[ "$_claudock_name" == claude-* ]] || return 0
    _claudock_suffix=${{_claudock_name#claude-}}
    (( ${{#_claudock_suffix}} >= 1 && ${{#_claudock_suffix}} <= 40 )) || return 0
    [[ "$_claudock_suffix" != *[^A-Za-z0-9_-]* ]] || return 0
    (( ! ${{+_claudock_seen[$_claudock_name]}} )) || return 0
    _claudock_seen[$_claudock_name]=1
  done
  local _claudock_auto_reserved=${{+_claudock_seen[claude-auto]}}
  if [[ -n "${{_claudock_auto_body-}}" && "${{functions[claude-auto]-}}" != "$_claudock_auto_body" ]]; then
    unset _claudock_auto_body
  fi
  if (( _claudock_auto_reserved )) && [[ -n "${{_claudock_auto_body-}}" ]]; then
    builtin unfunction claude-auto
    unset _claudock_auto_body
  fi
  # Forget user replacements; remove only exact bodies installed by us.
  for _claudock_name in "${{(@k)_claudock_profile_bodies}}"; do
    if [[ "${{functions[$_claudock_name]-}}" != "${{_claudock_profile_bodies[$_claudock_name]}}" ]]; then
      unset "_claudock_profile_bodies[$_claudock_name]"
    elif (( ! ${{+_claudock_seen[$_claudock_name]}} )); then
      builtin unfunction "$_claudock_name"
      unset "_claudock_profile_bodies[$_claudock_name]"
    fi
  done
  local _claudock_prefix={prefix}
  for _claudock_name in "${{_claudock_names[@]}}"; do
    # A registered profile reserves this name, including imported ones.
    # Keep existing v2/user wrappers; explicit claudock run still works.
    [[ "$_claudock_name" == claude-auto ]] && continue
    if (( ! ${{+_claudock_profile_bodies[$_claudock_name]}} )) && builtin whence -w -- "$_claudock_name" >/dev/null 2>&1; then
      continue
    fi
    functions[$_claudock_name]="${{_claudock_prefix}}'${{_claudock_name}}' -- \"\$@\""
    _claudock_profile_bodies[$_claudock_name]="${{functions[$_claudock_name]}}"
  done
  if (( ! _claudock_auto_reserved )); then
    if [[ -n "${{_claudock_auto_body-}}" ]] || ! builtin whence -w -- claude-auto >/dev/null 2>&1; then
      functions[claude-auto]={auto_body}
      _claudock_auto_body="${{functions[claude-auto]}}"
    fi
  fi
  return 0
}}

() {{
  emulate -L zsh
  setopt no_aliases
  typeset -gA _claudock_profile_bodies
  typeset -g _claudock_auto_body
  autoload -Uz add-zsh-hook
  add-zsh-hook precmd _claudock_sync_profiles
  add-zsh-hook preexec _claudock_sync_profiles
  _claudock_sync_profiles
}}
"#
    )
}

fn render_v4(cli_path: &str) -> String {
    let cli = shell_quote(cli_path);
    let prefix = shell_quote(&format!("command {cli} run "));
    format!(
        r#"# Managed by Claudock. Change shell integration in Claudock Settings.
# Adapter v4: managed profile shortcuts without account routing.
function claudock() {{
  command {cli} "$@"
}}

function _claudock_sync_profiles() {{
  emulate -L zsh
  setopt no_aliases
  local _claudock_output
  _claudock_output=$(command {cli} shell profile-names 2>/dev/null) || return 0
  local -a _claudock_lines _claudock_names
  _claudock_lines=("${{(@f)_claudock_output}}")
  [[ "${{_claudock_lines[1]-}}" == 'claudock-profile-names-v1' ]] || return 0
  _claudock_names=("${{_claudock_lines[@]:1}}")
  (( ${{#_claudock_names}} <= 1000 )) || return 0
  local -A _claudock_seen
  local _claudock_name _claudock_suffix
  # Validate the entire data batch before changing any existing shortcut.
  for _claudock_name in "${{_claudock_names[@]}}"; do
    [[ "$_claudock_name" == claude-* ]] || return 0
    _claudock_suffix=${{_claudock_name#claude-}}
    (( ${{#_claudock_suffix}} >= 1 && ${{#_claudock_suffix}} <= 40 )) || return 0
    [[ "$_claudock_suffix" != *[^A-Za-z0-9_-]* ]] || return 0
    (( ! ${{+_claudock_seen[$_claudock_name]}} )) || return 0
    _claudock_seen[$_claudock_name]=1
  done
  # Forget user replacements; remove only exact bodies installed by us.
  for _claudock_name in "${{(@k)_claudock_profile_bodies}}"; do
    if [[ "${{functions[$_claudock_name]-}}" != "${{_claudock_profile_bodies[$_claudock_name]}}" ]]; then
      unset "_claudock_profile_bodies[$_claudock_name]"
    elif (( ! ${{+_claudock_seen[$_claudock_name]}} )); then
      builtin unfunction "$_claudock_name"
      unset "_claudock_profile_bodies[$_claudock_name]"
    fi
  done
  local _claudock_prefix={prefix}
  for _claudock_name in "${{_claudock_names[@]}}"; do
    # A registered profile reserves this name, including imported ones.
    # Keep existing v2/user wrappers; explicit claudock run still works.
    [[ "$_claudock_name" == claude-auto ]] && continue
    if (( ! ${{+_claudock_profile_bodies[$_claudock_name]}} )) && builtin whence -w -- "$_claudock_name" >/dev/null 2>&1; then
      continue
    fi
    functions[$_claudock_name]="${{_claudock_prefix}}'${{_claudock_name}}' -- \"\$@\""
    _claudock_profile_bodies[$_claudock_name]="${{functions[$_claudock_name]}}"
  done
  return 0
}}

() {{
  emulate -L zsh
  setopt no_aliases
  typeset -gA _claudock_profile_bodies
  # Retire the v3 shortcut only while its body is still ours.
  if [[ -n "${{_claudock_auto_body-}}" && "${{functions[claude-auto]-}}" == "$_claudock_auto_body" ]]; then
    builtin unfunction claude-auto
  fi
  unset _claudock_auto_body
  autoload -Uz add-zsh-hook
  add-zsh-hook precmd _claudock_sync_profiles
  add-zsh-hook preexec _claudock_sync_profiles
  _claudock_sync_profiles
}}
"#
    )
}

fn render_v4_go(cli_path: &str) -> String {
    let cli = shell_quote(cli_path);
    let prefix = shell_quote(&format!("command {cli} run "));
    format!(
        r#"# Managed by Claudock. Change shell integration in Claudock Settings.
# Adapter v4: managed profile shortcuts without account routing.
function claudock() {{
  command {cli} "$@"
}}

function _claudock_sync_profiles() {{
  emulate -L zsh
  setopt no_aliases
  local _claudock_output
  _claudock_output=$(command {cli} shell profile-names 2>/dev/null) || return 0
  local -a _claudock_lines _claudock_names
  _claudock_lines=("${{(@f)_claudock_output}}")
  [[ "${{_claudock_lines[1]-}}" == 'claudock-profile-names-v1' ]] || return 0
  _claudock_names=("${{_claudock_lines[@]:1}}")
  (( ${{#_claudock_names}} <= 1000 )) || return 0
  local -A _claudock_seen
  local _claudock_name _claudock_suffix
  # Validate the entire data batch before changing any existing shortcut.
  for _claudock_name in "${{_claudock_names[@]}}"; do
    case "$_claudock_name" in
      claude-*) _claudock_suffix=${{_claudock_name#claude-}} ;;
      codex-*) _claudock_suffix=${{_claudock_name#codex-}} ;;
      *) return 0 ;;
    esac
    (( ${{#_claudock_suffix}} >= 1 && ${{#_claudock_suffix}} <= 40 )) || return 0
    [[ "$_claudock_suffix" != *[^A-Za-z0-9_-]* ]] || return 0
    (( ! ${{+_claudock_seen[$_claudock_name]}} )) || return 0
    _claudock_seen[$_claudock_name]=1
  done
  # Forget user replacements; remove only exact bodies installed by us.
  for _claudock_name in "${{(@k)_claudock_profile_bodies}}"; do
    if [[ "${{functions[$_claudock_name]-}}" != "${{_claudock_profile_bodies[$_claudock_name]}}" ]]; then
      unset "_claudock_profile_bodies[$_claudock_name]"
    elif (( ! ${{+_claudock_seen[$_claudock_name]}} )); then
      builtin unfunction "$_claudock_name"
      unset "_claudock_profile_bodies[$_claudock_name]"
    fi
  done
  local _claudock_prefix={prefix}
  for _claudock_name in "${{_claudock_names[@]}}"; do
    # A registered profile reserves this name, including imported ones.
    # Keep existing v2/user wrappers; explicit claudock run still works.
    [[ "$_claudock_name" == claude-auto ]] && continue
    if (( ! ${{+_claudock_profile_bodies[$_claudock_name]}} )) && builtin whence -w -- "$_claudock_name" >/dev/null 2>&1; then
      continue
    fi
    functions[$_claudock_name]="${{_claudock_prefix}}'${{_claudock_name}}' -- \"\$@\""
    _claudock_profile_bodies[$_claudock_name]="${{functions[$_claudock_name]}}"
  done
  return 0
}}

() {{
  emulate -L zsh
  setopt no_aliases
  typeset -gA _claudock_profile_bodies
  # Retire the v3 shortcut only while its body is still ours.
  if [[ -n "${{_claudock_auto_body-}}" && "${{functions[claude-auto]-}}" == "$_claudock_auto_body" ]]; then
    builtin unfunction claude-auto
  fi
  unset _claudock_auto_body
  autoload -Uz add-zsh-hook
  add-zsh-hook precmd _claudock_sync_profiles
  add-zsh-hook preexec _claudock_sync_profiles
  _claudock_sync_profiles
}}
"#
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;

    #[test]
    fn shell_integration_enable_upgrade_v1_to_v4_disable_and_zsh_exec() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path();

        // Create a stub executable that responds to `shell profile-names` and `run`.
        let cli = home.join("fake-claudock");
        fs::write(
            &cli,
            "#!/bin/sh\nif [ \"$1\" = \"shell\" ] && [ \"$2\" = \"profile-names\" ]; then\n  printf 'claudock-profile-names-v1\\nclaude-work\\n'\nelse\n  printf 'RAN:%s\\n' \"$*\"\nfi\n",
        )
        .unwrap();
        fs::set_permissions(&cli, fs::Permissions::from_mode(0o755)).unwrap();
        let cli_str = cli.to_string_lossy().into_owned();

        // Initial status is disabled and creates no files.
        assert!(!ShellIntegration::status(home).unwrap());
        assert!(!home.join(".config").exists());

        // Existing .zshrc content is preserved and backed up.
        fs::write(home.join(".zshrc"), "export FOO=bar\n").unwrap();

        // Simulate a v1 installation and upgrade to v4!
        let cfg = home.join(".config/claudock");
        fs::create_dir_all(&cfg).unwrap();
        fs::write(cfg.join("init.zsh"), ShellIntegration::render_v1(&cli_str)).unwrap();
        fs::write(
            cfg.join("integration.json"),
            serde_json::to_vec_pretty(&serde_json::json!({
                "cliPath": cli_str,
                "version": 1
            }))
            .unwrap(),
        )
        .unwrap();
        fs::write(home.join(".zshrc"), format!("export FOO=bar\n{BLOCK}")).unwrap();

        assert!(ShellIntegration::status(home).unwrap());
        assert!(ShellIntegration::upgrade_if_enabled(home).unwrap());
        assert!(!ShellIntegration::upgrade_if_enabled(home).unwrap());
        let upgraded_init = fs::read_to_string(cfg.join("init.zsh")).unwrap();
        assert_eq!(upgraded_init, ShellIntegration::render_v4(&cli_str));

        // Execute generated init.zsh in real zsh and invoke `claude-work hello world`!
        let out = Command::new("/bin/zsh")
            .args([
                "-f",
                "-c",
                "source \"$HOME/.config/claudock/init.zsh\" && claude-work hello 'a b'",
            ])
            .env("HOME", home)
            .output()
            .expect("run zsh");
        assert!(
            out.status.success(),
            "zsh failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert_eq!(
            String::from_utf8_lossy(&out.stdout),
            "RAN:run claude-work -- hello a b\n"
        );

        // Tampering with init.zsh is rejected as ModifiedFiles.
        fs::write(cfg.join("init.zsh"), "# user edited\n").unwrap();
        assert_eq!(
            ShellIntegration::status(home),
            Err(ShellIntegrationError::ModifiedFiles)
        );

        // Restore v4 and test disable + backup creation + re-enable.
        fs::write(cfg.join("init.zsh"), ShellIntegration::render_v4(&cli_str)).unwrap();
        ShellIntegration::disable(home).unwrap();
        assert!(!ShellIntegration::status(home).unwrap());
        assert_eq!(
            fs::read_to_string(home.join(".zshrc")).unwrap(),
            "export FOO=bar\n"
        );
        let backups: Vec<_> = fs::read_dir(home)
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| {
                e.file_name()
                    .to_string_lossy()
                    .starts_with(".zshrc.claudock-backup-")
            })
            .collect();
        assert!(!backups.is_empty());

        // Fresh enable works cleanly.
        ShellIntegration::enable(&cli_str, home).unwrap();
        assert!(ShellIntegration::status(home).unwrap());

        // ZDOTDIR in .zshenv is rejected.
        fs::write(home.join(".zshenv"), "export ZDOTDIR=/tmp/other\n").unwrap();
        assert_eq!(
            ShellIntegration::enable(&cli_str, home),
            Err(ShellIntegrationError::CustomZdotdir)
        );
    }

    #[test]
    fn v2_and_v3_upgrade_cleanly_to_v4() {
        for ver in [2u32, 3u32] {
            let dir = tempfile::tempdir().unwrap();
            let home = dir.path();
            let cli = home.join("cli");
            fs::write(&cli, "#!/bin/sh\nexit 0\n").unwrap();
            fs::set_permissions(&cli, fs::Permissions::from_mode(0o755)).unwrap();
            let cli_str = cli.to_string_lossy().into_owned();
            let cfg = home.join(".config/claudock");
            fs::create_dir_all(&cfg).unwrap();
            let script = if ver == 2 {
                ShellIntegration::render_v2(&cli_str)
            } else {
                ShellIntegration::render_v3(&cli_str)
            };
            fs::write(cfg.join("init.zsh"), script).unwrap();
            fs::write(
                cfg.join("integration.json"),
                serde_json::to_vec_pretty(&serde_json::json!({
                    "cliPath": cli_str,
                    "version": ver
                }))
                .unwrap(),
            )
            .unwrap();
            fs::write(home.join(".zshrc"), BLOCK).unwrap();

            assert!(ShellIntegration::status(home).unwrap());
            assert!(ShellIntegration::upgrade_if_enabled(home).unwrap());
            assert_eq!(
                fs::read_to_string(cfg.join("init.zsh")).unwrap(),
                ShellIntegration::render_v4(&cli_str)
            );
        }
    }
}
