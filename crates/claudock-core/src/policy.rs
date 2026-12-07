use crate::profile::{Profile, ProfileAuthKind};
#[cfg(target_os = "macos")]
use crate::secrets::uses_file_credential_store;
use crate::secrets::{MintTokenError, MintTokenStore};
use chrono::{DateTime, Utc};
use fs2::FileExt;
use std::collections::HashSet;
use std::env;
use std::ffi::CString;
use std::fmt;
use std::fs::{self, OpenOptions};
use std::io::{Read, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::thread;
use std::time::{Duration, Instant};
use uuid::Uuid;

pub const PREFERENCES_DOMAIN: &str = "io.github.claudeusage.ClaudeUsage";
pub const REQUIRE_INFERENCE_TOKEN_KEY: &str = "requireInferenceToken";
pub const CLAUDE_EXECUTABLE_KEY: &str = "claudeExecutable";
const MAXIMUM_PLIST_BYTES: u64 = 1_048_576;
const POLICY_LOCK_WAIT: Duration = Duration::from_secs(5);

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LaunchCredential {
    ConsoleAPIKey,
    ConsoleLogin,
    EndpointKey,
    Vertex,
    Codex,
    InferenceToken(String),
    ProfileLogin,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InferenceTokenPolicyError {
    TokenRequired(String),
    PreferenceNotSaved,
    PreferenceUnreadable,
    MintToken(MintTokenError),
}

impl InferenceTokenPolicyError {
    pub fn code(&self) -> &'static str {
        match self {
            Self::TokenRequired(_) => "token_required",
            Self::PreferenceNotSaved => "preference_not_saved",
            Self::PreferenceUnreadable => "preference_unreadable",
            Self::MintToken(err) => err.code(),
        }
    }
}

impl fmt::Display for InferenceTokenPolicyError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::TokenRequired(name) => write!(
                f,
                "{name} has no valid inference token and Claudock requires one. Create one with 'claudock profile setup-token {name}', then 'pbpaste | claudock profile set-token {name}'."
            ),
            Self::PreferenceNotSaved => {
                f.write_str("Claudock could not save the inference token requirement. Try again.")
            }
            Self::PreferenceUnreadable => {
                f.write_str("Claudock could not read the inference token requirement. Try again.")
            }
            Self::MintToken(err) => fmt::Display::fmt(err, f),
        }
    }
}

impl std::error::Error for InferenceTokenPolicyError {}

pub struct InferenceTokenPolicy;

impl InferenceTokenPolicy {
    pub fn preference_file(home: impl AsRef<Path>) -> PathBuf {
        home.as_ref()
            .join("Library/Preferences")
            .join(format!("{PREFERENCES_DOMAIN}.plist"))
    }

    pub fn is_required(home: impl AsRef<Path>) -> Result<bool, InferenceTokenPolicyError> {
        let home = home.as_ref();
        #[cfg(target_os = "macos")]
        if should_use_macos_defaults(home) {
            return macos_defaults_read_bool(REQUIRE_INFERENCE_TOKEN_KEY);
        }
        file_read_bool(home, REQUIRE_INFERENCE_TOKEN_KEY)
    }

    pub fn set_required(
        required: bool,
        home: impl AsRef<Path>,
    ) -> Result<(), InferenceTokenPolicyError> {
        let home = home.as_ref();
        #[cfg(target_os = "macos")]
        if should_use_macos_defaults(home) {
            return macos_defaults_write_bool(REQUIRE_INFERENCE_TOKEN_KEY, required);
        }
        file_write_bool(home, REQUIRE_INFERENCE_TOKEN_KEY, required)
    }

    /// Chooses the credential for a launch, matching `InferenceTokenPolicy.launchCredential`.
    pub fn launch_credential(
        profile: &Profile,
        claude_arguments: &[String],
        sign_in: bool,
        home: impl AsRef<Path>,
        now: DateTime<Utc>,
    ) -> Result<LaunchCredential, InferenceTokenPolicyError> {
        let require_token = Self::is_required(home.as_ref())?;
        Self::launch_credential_with(profile, claude_arguments, sign_in, require_token, |p| {
            MintTokenStore::read_for_launch(p, home.as_ref(), now)
        })
    }

    pub fn launch_credential_with_policy(
        profile: &Profile,
        claude_arguments: &[String],
        sign_in: bool,
        require_token: bool,
        home: impl AsRef<Path>,
        now: DateTime<Utc>,
    ) -> Result<LaunchCredential, InferenceTokenPolicyError> {
        Self::launch_credential_with(profile, claude_arguments, sign_in, require_token, |p| {
            MintTokenStore::read_for_launch(p, home.as_ref(), now)
        })
    }

    pub fn launch_credential_with<F>(
        profile: &Profile,
        claude_arguments: &[String],
        sign_in: bool,
        require_token: bool,
        read_launch_token: F,
    ) -> Result<LaunchCredential, InferenceTokenPolicyError>
    where
        F: FnOnce(&Profile) -> Result<Option<String>, MintTokenError>,
    {
        if sign_in {
            return Ok(LaunchCredential::ProfileLogin);
        }
        match profile.auth_kind {
            ProfileAuthKind::Vertex => return Ok(LaunchCredential::Vertex),
            ProfileAuthKind::Endpoint => return Ok(LaunchCredential::EndpointKey),
            ProfileAuthKind::ApiKey => return Ok(LaunchCredential::ConsoleAPIKey),
            ProfileAuthKind::ConsoleLogin => return Ok(LaunchCredential::ConsoleLogin),
            ProfileAuthKind::Codex => return Ok(LaunchCredential::Codex),
            ProfileAuthKind::Subscription => {}
        }
        if claude_arguments.first().map(String::as_str) == Some("setup-token") {
            return Ok(LaunchCredential::ProfileLogin);
        }
        if !require_token {
            return match read_launch_token(profile) {
                Ok(Some(token)) => Ok(LaunchCredential::InferenceToken(token)),
                Ok(None) => Ok(LaunchCredential::ProfileLogin),
                Err(err) => Err(InferenceTokenPolicyError::MintToken(err)),
            };
        }
        match read_launch_token(profile) {
            Ok(Some(token)) => Ok(LaunchCredential::InferenceToken(token)),
            _ => Err(InferenceTokenPolicyError::TokenRequired(profile.name())),
        }
    }
}

pub struct ClaudeExecutable;

impl ClaudeExecutable {
    pub fn find(
        path_env: Option<&str>,
        custom_path: Option<&str>,
        home: impl AsRef<Path>,
    ) -> Option<String> {
        Self::find_program("claude", path_env, custom_path, home)
    }

    pub fn find_program(
        program: &str,
        path_env: Option<&str>,
        custom_path: Option<&str>,
        home: impl AsRef<Path>,
    ) -> Option<String> {
        let home = home.as_ref();
        let home_str = home.to_string_lossy();
        let mut candidates = Vec::new();
        if program == "claude" {
            let configured = custom_path
                .map(str::to_owned)
                .or_else(|| read_configured_executable(home));
            if let Some(custom) = configured
                && !custom.is_empty()
            {
                candidates.push(custom);
            }
        }
        candidates.push(format!("{home_str}/.local/bin/{program}"));
        let path_val = path_env
            .map(str::to_owned)
            .or_else(|| env::var("PATH").ok())
            .unwrap_or_default();
        for dir in path_val.split(':').filter(|s| s.starts_with('/')) {
            candidates.push(format!("{dir}/{program}"));
        }
        candidates.push(format!("/opt/homebrew/bin/{program}"));
        candidates.push(format!("/usr/local/bin/{program}"));
        candidates.push(format!("{home_str}/.npm-global/bin/{program}"));
        candidates.push(format!("{home_str}/.bun/bin/{program}"));

        let self_id = env::current_exe()
            .ok()
            .and_then(|p| fs::metadata(p).ok())
            .map(|m| (m.dev(), m.ino()));
        candidates
            .into_iter()
            .find(|candidate| is_executable_file(candidate, self_id))
    }
}

fn is_executable_file(path: &str, self_id: Option<(u64, u64)>) -> bool {
    if !path.starts_with('/') || path.as_bytes().contains(&0) {
        return false;
    }
    let Ok(meta) = fs::metadata(path) else {
        return false;
    };
    if !meta.is_file() {
        return false;
    }
    if let Some((dev, ino)) = self_id
        && meta.dev() == dev
        && meta.ino() == ino
    {
        return false;
    }
    let Ok(cpath) = CString::new(Path::new(path).as_os_str().as_bytes()) else {
        return false;
    };
    unsafe { libc::access(cpath.as_ptr(), libc::X_OK) == 0 }
}

fn read_configured_executable(home: &Path) -> Option<String> {
    #[cfg(target_os = "macos")]
    if should_use_macos_defaults(home) {
        return macos_defaults_read_string(CLAUDE_EXECUTABLE_KEY);
    }
    file_read_string(home, CLAUDE_EXECUTABLE_KEY)
}

// ---------------------------------------------------------------------------
// macOS `/usr/bin/defaults` backend (only when pointing at real user HOME)
// ---------------------------------------------------------------------------

#[cfg(target_os = "macos")]
fn should_use_macos_defaults(home: &Path) -> bool {
    if uses_file_credential_store() {
        return false;
    }
    let Some(real_home) = real_user_home() else {
        return false;
    };
    let lhs = fs::canonicalize(home).unwrap_or_else(|_| home.to_path_buf());
    let rhs = fs::canonicalize(&real_home).unwrap_or(real_home);
    lhs == rhs
}

#[cfg(target_os = "macos")]
fn real_user_home() -> Option<PathBuf> {
    let euid = unsafe { libc::geteuid() };
    let pw = unsafe { libc::getpwuid(euid) };
    if !pw.is_null() && !unsafe { (*pw).pw_dir }.is_null() {
        let cstr = unsafe { std::ffi::CStr::from_ptr((*pw).pw_dir) };
        if let Ok(text) = cstr.to_str()
            && text.starts_with('/')
        {
            return Some(PathBuf::from(text));
        }
    }
    None
}

#[cfg(target_os = "macos")]
fn run_defaults(args: &[&str]) -> Result<(Vec<u8>, Vec<u8>, bool), ()> {
    use std::process::{Command, Stdio};
    let mut child = Command::new("/usr/bin/defaults")
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|_| ())?;
    let stdout = child.stdout.take().ok_or(())?;
    let stderr = child.stderr.take().ok_or(())?;
    let out_handle = thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = stdout.take(65_536).read_to_end(&mut buf);
        buf
    });
    let err_handle = thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = stderr.take(65_536).read_to_end(&mut buf);
        buf
    });
    let deadline = Instant::now() + Duration::from_secs(5);
    let status = loop {
        match child.try_wait() {
            Ok(Some(st)) => break st,
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    let _ = out_handle.join();
                    let _ = err_handle.join();
                    return Err(());
                }
                thread::sleep(Duration::from_millis(5));
            }
            Err(_) => {
                let _ = child.kill();
                let _ = child.wait();
                let _ = out_handle.join();
                let _ = err_handle.join();
                return Err(());
            }
        }
    };
    let out = out_handle.join().map_err(|_| ())?;
    let err = err_handle.join().map_err(|_| ())?;
    Ok((out, err, status.success()))
}

#[cfg(target_os = "macos")]
fn macos_defaults_read_bool(key: &str) -> Result<bool, InferenceTokenPolicyError> {
    let (out, diag, ok) = run_defaults(&["read", PREFERENCES_DOMAIN, key])
        .map_err(|_| InferenceTokenPolicyError::PreferenceUnreadable)?;
    if !ok {
        let stderr = String::from_utf8_lossy(&diag);
        if stderr.contains("does not exist") {
            return Ok(false);
        }
        return Err(InferenceTokenPolicyError::PreferenceUnreadable);
    }
    match String::from_utf8_lossy(&out).trim() {
        "1" | "true" | "YES" => Ok(true),
        "0" | "false" | "NO" => Ok(false),
        _ => Err(InferenceTokenPolicyError::PreferenceUnreadable),
    }
}

#[cfg(target_os = "macos")]
fn macos_defaults_write_bool(key: &str, required: bool) -> Result<(), InferenceTokenPolicyError> {
    if required {
        let (_, _, ok) = run_defaults(&["write", PREFERENCES_DOMAIN, key, "-bool", "true"])
            .map_err(|_| InferenceTokenPolicyError::PreferenceNotSaved)?;
        if !ok {
            return Err(InferenceTokenPolicyError::PreferenceNotSaved);
        }
    } else {
        let (_, diag, exists) = run_defaults(&["read", PREFERENCES_DOMAIN, key])
            .map_err(|_| InferenceTokenPolicyError::PreferenceNotSaved)?;
        if !exists && !String::from_utf8_lossy(&diag).contains("does not exist") {
            return Err(InferenceTokenPolicyError::PreferenceNotSaved);
        }
        if exists {
            let (_, _, ok) = run_defaults(&["delete", PREFERENCES_DOMAIN, key])
                .map_err(|_| InferenceTokenPolicyError::PreferenceNotSaved)?;
            if !ok {
                return Err(InferenceTokenPolicyError::PreferenceNotSaved);
            }
        }
    }
    let readback =
        macos_defaults_read_bool(key).map_err(|_| InferenceTokenPolicyError::PreferenceNotSaved)?;
    if readback != required {
        return Err(InferenceTokenPolicyError::PreferenceNotSaved);
    }
    Ok(())
}

#[cfg(target_os = "macos")]
fn macos_defaults_read_string(key: &str) -> Option<String> {
    let (out, _, ok) = run_defaults(&["read", PREFERENCES_DOMAIN, key]).ok()?;
    if !ok {
        return None;
    }
    let text = String::from_utf8(out).ok()?;
    let trimmed = text.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_owned())
}

// ---------------------------------------------------------------------------
// Isolated XML plist file backend (Linux, tests, non-real HOME)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
struct PlistPair {
    key: String,
    raw_value: String,
}

fn read_plist_file(path: &Path) -> Result<Option<Vec<u8>>, InferenceTokenPolicyError> {
    let file = match OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC)
        .open(path)
    {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(_) => return Err(InferenceTokenPolicyError::PreferenceUnreadable),
    };
    let meta = file
        .metadata()
        .map_err(|_| InferenceTokenPolicyError::PreferenceUnreadable)?;
    if !meta.is_file()
        || meta.nlink() != 1
        || meta.uid() != unsafe { libc::geteuid() }
        || meta.len() > MAXIMUM_PLIST_BYTES
    {
        return Err(InferenceTokenPolicyError::PreferenceUnreadable);
    }
    let mut data = Vec::with_capacity((meta.len() as usize).min(4096));
    file.take(MAXIMUM_PLIST_BYTES + 1)
        .read_to_end(&mut data)
        .map_err(|_| InferenceTokenPolicyError::PreferenceUnreadable)?;
    if data.len() as u64 > MAXIMUM_PLIST_BYTES {
        return Err(InferenceTokenPolicyError::PreferenceUnreadable);
    }
    Ok(Some(data))
}

fn file_read_bool(home: &Path, key: &str) -> Result<bool, InferenceTokenPolicyError> {
    let path = InferenceTokenPolicy::preference_file(home);
    let Some(data) = read_plist_file(&path)? else {
        return Ok(false);
    };
    let pairs = parse_plist_xml(&data)?;
    bool_in_pairs(&pairs, key)
}

fn file_read_string(home: &Path, key: &str) -> Option<String> {
    let path = InferenceTokenPolicy::preference_file(home);
    let data = read_plist_file(&path).ok()??;
    let pairs = parse_plist_xml(&data).ok()?;
    let pair = pairs.into_iter().find(|p| p.key == key)?;
    let trimmed = pair.raw_value.trim();
    let inner = trimmed
        .strip_prefix("<string>")?
        .strip_suffix("</string>")?;
    let val = xml_unescape(inner).ok()?;
    (!val.is_empty()).then_some(val)
}

fn file_write_bool(
    home: &Path,
    key: &str,
    required: bool,
) -> Result<(), InferenceTokenPolicyError> {
    let path = InferenceTokenPolicy::preference_file(home);
    let dir = path
        .parent()
        .ok_or(InferenceTokenPolicyError::PreferenceNotSaved)?;
    fs::create_dir_all(dir).map_err(|_| InferenceTokenPolicyError::PreferenceNotSaved)?;

    let lock_path = dir.join(".claudock-require-token-lock");
    let lock = OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(&lock_path)
        .map_err(|_| InferenceTokenPolicyError::PreferenceNotSaved)?;
    let meta = lock
        .metadata()
        .map_err(|_| InferenceTokenPolicyError::PreferenceNotSaved)?;
    if !meta.is_file() || meta.nlink() != 1 || meta.uid() != unsafe { libc::geteuid() } {
        return Err(InferenceTokenPolicyError::PreferenceNotSaved);
    }
    let _ = lock.set_permissions(fs::Permissions::from_mode(0o600));

    let deadline = Instant::now() + POLICY_LOCK_WAIT;
    loop {
        match FileExt::try_lock_exclusive(&lock) {
            Ok(()) => break,
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                if Instant::now() >= deadline {
                    return Err(InferenceTokenPolicyError::PreferenceNotSaved);
                }
                thread::sleep(Duration::from_millis(10));
            }
            Err(_) => return Err(InferenceTokenPolicyError::PreferenceNotSaved),
        }
    }

    let outcome = (|| -> Result<(), InferenceTokenPolicyError> {
        let mut pairs = match read_plist_file(&path)
            .map_err(|_| InferenceTokenPolicyError::PreferenceNotSaved)?
        {
            Some(data) => {
                parse_plist_xml(&data).map_err(|_| InferenceTokenPolicyError::PreferenceNotSaved)?
            }
            None => Vec::new(),
        };
        // Reject corrupted value type for the target key before overwriting.
        bool_in_pairs(&pairs, key).map_err(|_| InferenceTokenPolicyError::PreferenceNotSaved)?;

        pairs.retain(|p| p.key != key);
        if required {
            pairs.push(PlistPair {
                key: key.to_owned(),
                raw_value: "<true/>".to_owned(),
            });
        }
        let rendered = render_plist_xml(&pairs);
        if rendered.len() as u64 > MAXIMUM_PLIST_BYTES {
            return Err(InferenceTokenPolicyError::PreferenceNotSaved);
        }

        let tmp = dir.join(format!(".claudock-policy-{}.tmp", Uuid::new_v4()));
        let mut file = OpenOptions::new()
            .create_new(true)
            .write(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
            .open(&tmp)
            .map_err(|_| InferenceTokenPolicyError::PreferenceNotSaved)?;
        let write_ok = (|| -> std::io::Result<()> {
            file.write_all(rendered.as_bytes())?;
            file.set_permissions(fs::Permissions::from_mode(0o600))?;
            file.sync_all()?;
            Ok(())
        })();
        drop(file);
        if write_ok.is_err() {
            let _ = fs::remove_file(&tmp);
            return Err(InferenceTokenPolicyError::PreferenceNotSaved);
        }
        if fs::rename(&tmp, &path).is_err() {
            let _ = fs::remove_file(&tmp);
            return Err(InferenceTokenPolicyError::PreferenceNotSaved);
        }
        if let Ok(dir_fd) = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_DIRECTORY | libc::O_CLOEXEC)
            .open(dir)
        {
            let _ = dir_fd.sync_all();
        }
        let readback =
            file_read_bool(home, key).map_err(|_| InferenceTokenPolicyError::PreferenceNotSaved)?;
        if readback != required {
            return Err(InferenceTokenPolicyError::PreferenceNotSaved);
        }
        Ok(())
    })();

    let _ = FileExt::unlock(&lock);
    outcome
}

fn bool_in_pairs(pairs: &[PlistPair], key: &str) -> Result<bool, InferenceTokenPolicyError> {
    for pair in pairs {
        if pair.key != key {
            continue;
        }
        let trimmed = pair.raw_value.trim();
        if trimmed == "<true/>" || trimmed == "<true></true>" || trimmed == "<true />" {
            return Ok(true);
        }
        if trimmed == "<false/>" || trimmed == "<false></false>" || trimmed == "<false />" {
            return Ok(false);
        }
        if let Some(inner) = trimmed
            .strip_prefix("<integer>")
            .and_then(|s| s.strip_suffix("</integer>"))
            && let Ok(val) = inner.trim().parse::<i64>()
        {
            return Ok(val != 0);
        }
        return Err(InferenceTokenPolicyError::PreferenceUnreadable);
    }
    Ok(false)
}

fn render_plist_xml(pairs: &[PlistPair]) -> String {
    let mut out = String::from(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n<plist version=\"1.0\"><dict>\n",
    );
    for pair in pairs {
        out.push_str("<key>");
        out.push_str(&xml_escape(&pair.key));
        out.push_str("</key>");
        out.push_str(&pair.raw_value);
    }
    out.push_str("\n</dict></plist>\n");
    out
}

fn parse_plist_xml(data: &[u8]) -> Result<Vec<PlistPair>, InferenceTokenPolicyError> {
    let text =
        std::str::from_utf8(data).map_err(|_| InferenceTokenPolicyError::PreferenceUnreadable)?;
    let mut cur = XmlCursor { s: text, pos: 0 };
    cur.skip_prolog()?;
    cur.expect_open_tag("plist")?;
    cur.skip_ws_and_comments()?;
    if cur.consume_self_closing("dict") {
        cur.skip_ws_and_comments()?;
        cur.expect_close_tag("plist")?;
        cur.skip_ws_and_comments()?;
        if !cur.is_eof() {
            return Err(InferenceTokenPolicyError::PreferenceUnreadable);
        }
        return Ok(Vec::new());
    }
    cur.expect_open_tag("dict")?;
    let mut pairs = Vec::new();
    let mut seen = HashSet::new();
    loop {
        cur.skip_ws_and_comments()?;
        if cur.consume_close_tag("dict") {
            break;
        }
        let key = cur.read_key_element()?;
        if !seen.insert(key.clone()) {
            return Err(InferenceTokenPolicyError::PreferenceUnreadable);
        }
        cur.skip_ws_and_comments()?;
        let raw_value = cur.read_any_element(0)?;
        pairs.push(PlistPair { key, raw_value });
    }
    cur.skip_ws_and_comments()?;
    cur.expect_close_tag("plist")?;
    cur.skip_ws_and_comments()?;
    if !cur.is_eof() {
        return Err(InferenceTokenPolicyError::PreferenceUnreadable);
    }
    Ok(pairs)
}

struct XmlCursor<'a> {
    s: &'a str,
    pos: usize,
}

impl<'a> XmlCursor<'a> {
    fn rest(&self) -> &'a str {
        &self.s[self.pos..]
    }

    fn is_eof(&self) -> bool {
        self.pos >= self.s.len()
    }

    fn skip_ws(&mut self) {
        let rest = self.rest();
        let trimmed = rest.trim_start_matches([' ', '\t', '\n', '\r']);
        self.pos = self.s.len() - trimmed.len();
    }

    fn skip_ws_and_comments(&mut self) -> Result<(), InferenceTokenPolicyError> {
        loop {
            self.skip_ws();
            if self.rest().starts_with("<!--") {
                let end = self
                    .rest()
                    .find("-->")
                    .ok_or(InferenceTokenPolicyError::PreferenceUnreadable)?;
                self.pos += end + 3;
            } else {
                break;
            }
        }
        Ok(())
    }

    fn skip_prolog(&mut self) -> Result<(), InferenceTokenPolicyError> {
        if self.rest().starts_with('\u{FEFF}') {
            self.pos += '\u{FEFF}'.len_utf8();
        }
        loop {
            self.skip_ws_and_comments()?;
            if self.rest().starts_with("<?") {
                let end = self
                    .rest()
                    .find("?>")
                    .ok_or(InferenceTokenPolicyError::PreferenceUnreadable)?;
                self.pos += end + 2;
            } else if self.rest().starts_with("<!DOCTYPE") {
                let end = self
                    .rest()
                    .find('>')
                    .ok_or(InferenceTokenPolicyError::PreferenceUnreadable)?;
                self.pos += end + 1;
            } else {
                break;
            }
        }
        Ok(())
    }

    fn consume_self_closing(&mut self, tag: &str) -> bool {
        let saved = self.pos;
        if let Ok((name, self_closing)) = self.parse_start_tag()
            && name == tag
            && self_closing
        {
            return true;
        }
        self.pos = saved;
        false
    }

    fn expect_open_tag(&mut self, expected: &str) -> Result<(), InferenceTokenPolicyError> {
        let (name, self_closing) = self.parse_start_tag()?;
        if name == expected && !self_closing {
            Ok(())
        } else {
            Err(InferenceTokenPolicyError::PreferenceUnreadable)
        }
    }

    fn consume_close_tag(&mut self, expected: &str) -> bool {
        let saved = self.pos;
        if self.expect_close_tag(expected).is_ok() {
            return true;
        }
        self.pos = saved;
        false
    }

    fn expect_close_tag(&mut self, expected: &str) -> Result<(), InferenceTokenPolicyError> {
        if !self.rest().starts_with("</") {
            return Err(InferenceTokenPolicyError::PreferenceUnreadable);
        }
        let end = self
            .rest()
            .find('>')
            .ok_or(InferenceTokenPolicyError::PreferenceUnreadable)?;
        let inner = self.rest()[2..end].trim();
        if inner != expected {
            return Err(InferenceTokenPolicyError::PreferenceUnreadable);
        }
        self.pos += end + 1;
        Ok(())
    }

    fn parse_start_tag(&mut self) -> Result<(&'a str, bool), InferenceTokenPolicyError> {
        if !self.rest().starts_with('<')
            || self.rest().starts_with("</")
            || self.rest().starts_with("<!")
            || self.rest().starts_with("<?")
        {
            return Err(InferenceTokenPolicyError::PreferenceUnreadable);
        }
        let bytes = self.rest().as_bytes();
        let mut i = 1;
        let mut quote: Option<u8> = None;
        while i < bytes.len() {
            let b = bytes[i];
            if let Some(q) = quote {
                if b == q {
                    quote = None;
                }
            } else if b == b'"' || b == b'\'' {
                quote = Some(b);
            } else if b == b'>' {
                break;
            }
            i += 1;
        }
        if i >= bytes.len() || bytes[i] != b'>' {
            return Err(InferenceTokenPolicyError::PreferenceUnreadable);
        }
        let inside = &self.rest()[1..i];
        let (body, self_closing) = match inside.strip_suffix('/') {
            Some(b) => (b.trim(), true),
            None => (inside.trim(), false),
        };
        let name = body.split([' ', '\t', '\n', '\r']).next().unwrap_or("");
        if name.is_empty()
            || !name
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b':' | b'.'))
        {
            return Err(InferenceTokenPolicyError::PreferenceUnreadable);
        }
        self.pos += i + 1;
        Ok((name, self_closing))
    }

    fn read_key_element(&mut self) -> Result<String, InferenceTokenPolicyError> {
        self.expect_open_tag("key")?;
        let close = self
            .rest()
            .find("</key>")
            .ok_or(InferenceTokenPolicyError::PreferenceUnreadable)?;
        let raw = &self.rest()[..close];
        if raw.contains('<') {
            return Err(InferenceTokenPolicyError::PreferenceUnreadable);
        }
        self.pos += close + "</key>".len();
        xml_unescape(raw)
    }

    fn read_any_element(&mut self, depth: usize) -> Result<String, InferenceTokenPolicyError> {
        if depth > 64 {
            return Err(InferenceTokenPolicyError::PreferenceUnreadable);
        }
        let start = self.pos;
        let (name, self_closing) = self.parse_start_tag()?;
        if self_closing {
            return Ok(self.s[start..self.pos].to_owned());
        }
        loop {
            if self.is_eof() {
                return Err(InferenceTokenPolicyError::PreferenceUnreadable);
            }
            if self.rest().starts_with("</") {
                self.expect_close_tag(name)?;
                return Ok(self.s[start..self.pos].to_owned());
            } else if self.rest().starts_with("<!--") {
                let end = self
                    .rest()
                    .find("-->")
                    .ok_or(InferenceTokenPolicyError::PreferenceUnreadable)?;
                self.pos += end + 3;
            } else if self.rest().starts_with('<') {
                let _ = self.read_any_element(depth + 1)?;
            } else {
                let next_lt = self
                    .rest()
                    .find('<')
                    .ok_or(InferenceTokenPolicyError::PreferenceUnreadable)?;
                self.pos += next_lt;
            }
        }
    }
}

fn xml_escape(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for ch in input.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            other => out.push(other),
        }
    }
    out
}

fn xml_unescape(input: &str) -> Result<String, InferenceTokenPolicyError> {
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(idx) = rest.find('&') {
        out.push_str(&rest[..idx]);
        rest = &rest[idx + 1..];
        let semi = rest
            .find(';')
            .ok_or(InferenceTokenPolicyError::PreferenceUnreadable)?;
        let entity = &rest[..semi];
        rest = &rest[semi + 1..];
        match entity {
            "amp" => out.push('&'),
            "lt" => out.push('<'),
            "gt" => out.push('>'),
            "quot" => out.push('"'),
            "apos" => out.push('\''),
            num if num.starts_with("#x") || num.starts_with("#X") => {
                let code = u32::from_str_radix(&num[2..], 16)
                    .map_err(|_| InferenceTokenPolicyError::PreferenceUnreadable)?;
                let ch =
                    char::from_u32(code).ok_or(InferenceTokenPolicyError::PreferenceUnreadable)?;
                out.push(ch);
            }
            num if num.starts_with('#') => {
                let code = num[1..]
                    .parse::<u32>()
                    .map_err(|_| InferenceTokenPolicyError::PreferenceUnreadable)?;
                let ch =
                    char::from_u32(code).ok_or(InferenceTokenPolicyError::PreferenceUnreadable)?;
                out.push(ch);
            }
            _ => return Err(InferenceTokenPolicyError::PreferenceUnreadable),
        }
    }
    out.push_str(rest);
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plist_policy_round_trip_preserves_unrelated_keys() {
        let dir = tempfile::tempdir().unwrap();
        let prefs = InferenceTokenPolicy::preference_file(dir.path());
        fs::create_dir_all(prefs.parent().unwrap()).unwrap();
        let initial = r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>claudeExecutable</key>
  <string>/opt/custom/bin/claude</string>
  <key>nested</key>
  <dict><key>flag</key><integer>42</integer></dict>
</dict>
</plist>
"#;
        fs::write(&prefs, initial).unwrap();
        fs::set_permissions(&prefs, fs::Permissions::from_mode(0o600)).unwrap();

        assert!(!InferenceTokenPolicy::is_required(dir.path()).unwrap());
        InferenceTokenPolicy::set_required(true, dir.path()).unwrap();
        assert!(InferenceTokenPolicy::is_required(dir.path()).unwrap());
        assert_eq!(
            file_read_string(dir.path(), CLAUDE_EXECUTABLE_KEY).as_deref(),
            Some("/opt/custom/bin/claude")
        );
        let text = fs::read_to_string(&prefs).unwrap();
        assert!(text.contains("<key>nested</key>"));
        assert!(text.contains("<integer>42</integer>"));

        InferenceTokenPolicy::set_required(false, dir.path()).unwrap();
        assert!(!InferenceTokenPolicy::is_required(dir.path()).unwrap());
        let text_off = fs::read_to_string(&prefs).unwrap();
        assert!(!text_off.contains(REQUIRE_INFERENCE_TOKEN_KEY));
        assert!(text_off.contains("<key>claudeExecutable</key>"));
    }

    #[test]
    fn claude_executable_finds_custom_standard_and_path() {
        let dir = tempfile::tempdir().unwrap();
        let local_bin = dir.path().join(".local/bin");
        fs::create_dir_all(&local_bin).unwrap();
        let home_exe = local_bin.join("claude");
        fs::write(&home_exe, "#!/bin/sh\nexit 0\n").unwrap();
        fs::set_permissions(&home_exe, fs::Permissions::from_mode(0o755)).unwrap();

        // ~/.local/bin/claude takes precedence over system /opt/homebrew and /usr/local.
        let found = ClaudeExecutable::find(Some("/nonexistent"), None, dir.path());
        assert_eq!(found.as_deref(), Some(home_exe.to_str().unwrap()));

        // Explicit custom path takes precedence over ~/.local/bin/claude.
        let custom = dir.path().join("my-claude");
        fs::write(&custom, "#!/bin/sh\nexit 0\n").unwrap();
        fs::set_permissions(&custom, fs::Permissions::from_mode(0o755)).unwrap();
        let found_custom = ClaudeExecutable::find(
            Some("/nonexistent"),
            Some(custom.to_str().unwrap()),
            dir.path(),
        );
        assert_eq!(found_custom.as_deref(), Some(custom.to_str().unwrap()));

        // Configured preference key in plist also takes precedence over ~/.local/bin/claude.
        let prefs = InferenceTokenPolicy::preference_file(dir.path());
        fs::create_dir_all(prefs.parent().unwrap()).unwrap();
        fs::write(
            &prefs,
            format!(
                "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<plist version=\"1.0\"><dict><key>claudeExecutable</key><string>{}</string></dict></plist>\n",
                custom.display()
            ),
        )
        .unwrap();
        let found_pref = ClaudeExecutable::find(Some("/nonexistent"), None, dir.path());
        assert_eq!(found_pref.as_deref(), Some(custom.to_str().unwrap()));
    }

    #[test]
    fn launch_credential_matches_swift_policy_and_auth_kinds() {
        let mut sub = Profile::new("claude-alpha", "/synthetic/alpha");
        sub.managed = true;

        // Non-subscription kinds always map to their own credential without consulting mint.
        for (kind, expected) in [
            (ProfileAuthKind::ApiKey, LaunchCredential::ConsoleAPIKey),
            (
                ProfileAuthKind::ConsoleLogin,
                LaunchCredential::ConsoleLogin,
            ),
            (ProfileAuthKind::Endpoint, LaunchCredential::EndpointKey),
            (ProfileAuthKind::Vertex, LaunchCredential::Vertex),
            (ProfileAuthKind::Codex, LaunchCredential::Codex),
        ] {
            let mut p = sub.clone();
            p.auth_kind = kind;
            for req in [false, true] {
                let got = InferenceTokenPolicy::launch_credential_with(&p, &[], false, req, |_| {
                    panic!("must not read mint token for {kind:?}")
                })
                .unwrap();
                assert_eq!(got, expected);
            }
        }

        // Sign-in and first-arg `setup-token` always use ProfileLogin.
        for req in [false, true] {
            assert_eq!(
                InferenceTokenPolicy::launch_credential_with(&sub, &[], true, req, |_| {
                    Err(MintTokenError::KeychainUnavailable)
                })
                .unwrap(),
                LaunchCredential::ProfileLogin
            );
            assert_eq!(
                InferenceTokenPolicy::launch_credential_with(
                    &sub,
                    &["setup-token".to_owned()],
                    false,
                    req,
                    |_| Err(MintTokenError::TokenExpired),
                )
                .unwrap(),
                LaunchCredential::ProfileLogin
            );
        }

        // Require-token OFF: None falls back to ProfileLogin; errors propagate as MintToken(err).
        assert_eq!(
            InferenceTokenPolicy::launch_credential_with(&sub, &[], false, false, |_| Ok(None))
                .unwrap(),
            LaunchCredential::ProfileLogin
        );
        assert_eq!(
            InferenceTokenPolicy::launch_credential_with(&sub, &[], false, false, |_| {
                Ok(Some("tok-1".to_owned()))
            })
            .unwrap(),
            LaunchCredential::InferenceToken("tok-1".to_owned())
        );
        assert_eq!(
            InferenceTokenPolicy::launch_credential_with(&sub, &[], false, false, |_| {
                Err(MintTokenError::TokenExpired)
            }),
            Err(InferenceTokenPolicyError::MintToken(
                MintTokenError::TokenExpired
            ))
        );
        assert_eq!(
            InferenceTokenPolicy::launch_credential_with(&sub, &[], false, false, |_| {
                Err(MintTokenError::AccountMismatch)
            }),
            Err(InferenceTokenPolicyError::MintToken(
                MintTokenError::AccountMismatch
            ))
        );

        // Require-token ON: missing or any error returns TokenRequired(name).
        for outcome in [
            Ok(None),
            Err(MintTokenError::TokenExpired),
            Err(MintTokenError::AccountMismatch),
            Err(MintTokenError::KeychainUnavailable),
        ] {
            assert_eq!(
                InferenceTokenPolicy::launch_credential_with(&sub, &[], false, true, |_| outcome),
                Err(InferenceTokenPolicyError::TokenRequired("alpha".to_owned()))
            );
        }
        assert_eq!(
            InferenceTokenPolicy::launch_credential_with(&sub, &[], false, true, |_| {
                Ok(Some("tok-2".to_owned()))
            })
            .unwrap(),
            LaunchCredential::InferenceToken("tok-2".to_owned())
        );
    }
}
