use crate::profile::{Profile, ProfileAuthKind};
#[cfg(target_os = "macos")]
use crate::secrets::uses_file_credential_store;
use std::collections::HashSet;
use std::env;
use std::ffi::CString;
use std::fs::{self, OpenOptions};
use std::io::Read;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
#[cfg(target_os = "macos")]
use std::thread;
#[cfg(target_os = "macos")]
use std::time::{Duration, Instant};

pub const PREFERENCES_DOMAIN: &str = "io.github.claudeusage.ClaudeUsage";
pub const CLAUDE_EXECUTABLE_KEY: &str = "claudeExecutable";
const MAXIMUM_PLIST_BYTES: u64 = 1_048_576;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LaunchCredential {
    ProfileLogin,
    ApiKey,
    ConsoleLogin,
    EndpointKey,
    Vertex,
    Codex,
}

impl LaunchCredential {
    /// Chooses the credential strategy for launching `profile`.
    /// Sign-in flows always run directly against the profile's own Claude Code login.
    pub fn for_profile(profile: &Profile, sign_in: bool) -> Self {
        if sign_in {
            return Self::ProfileLogin;
        }
        match profile.auth_kind {
            ProfileAuthKind::Subscription => Self::ProfileLogin,
            ProfileAuthKind::ApiKey => Self::ApiKey,
            ProfileAuthKind::ConsoleLogin => Self::ConsoleLogin,
            ProfileAuthKind::Endpoint => Self::EndpointKey,
            ProfileAuthKind::Vertex => Self::Vertex,
            ProfileAuthKind::Codex => Self::Codex,
        }
    }
}

pub struct ClaudeExecutable;

impl ClaudeExecutable {
    pub fn preference_file(home: impl AsRef<Path>) -> PathBuf {
        home.as_ref()
            .join("Library/Preferences")
            .join(format!("{PREFERENCES_DOMAIN}.plist"))
    }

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
// Isolated XML plist file reader (Linux, tests, non-real HOME)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
struct PlistPair {
    key: String,
    raw_value: String,
}

fn read_plist_file(path: &Path) -> Option<Vec<u8>> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC)
        .open(path)
        .ok()?;
    let meta = file.metadata().ok()?;
    if !meta.is_file()
        || meta.nlink() != 1
        || meta.uid() != unsafe { libc::geteuid() }
        || meta.len() > MAXIMUM_PLIST_BYTES
    {
        return None;
    }
    let mut data = Vec::with_capacity((meta.len() as usize).min(4096));
    file.take(MAXIMUM_PLIST_BYTES + 1)
        .read_to_end(&mut data)
        .ok()?;
    if data.len() as u64 > MAXIMUM_PLIST_BYTES {
        return None;
    }
    Some(data)
}

fn file_read_string(home: &Path, key: &str) -> Option<String> {
    let path = ClaudeExecutable::preference_file(home);
    let data = read_plist_file(&path)?;
    let pairs = parse_plist_xml(&data)?;
    let pair = pairs.into_iter().find(|p| p.key == key)?;
    let trimmed = pair.raw_value.trim();
    let inner = trimmed
        .strip_prefix("<string>")?
        .strip_suffix("</string>")?;
    let val = xml_unescape(inner)?;
    (!val.is_empty()).then_some(val)
}

fn parse_plist_xml(data: &[u8]) -> Option<Vec<PlistPair>> {
    let text = std::str::from_utf8(data).ok()?;
    let mut cur = XmlCursor { s: text, pos: 0 };
    cur.skip_prolog()?;
    cur.expect_open_tag("plist")?;
    cur.skip_ws_and_comments()?;
    if cur.consume_self_closing("dict") {
        cur.skip_ws_and_comments()?;
        cur.expect_close_tag("plist")?;
        cur.skip_ws_and_comments()?;
        if !cur.is_eof() {
            return None;
        }
        return Some(Vec::new());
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
            return None;
        }
        cur.skip_ws_and_comments()?;
        let raw_value = cur.read_any_element(0)?;
        pairs.push(PlistPair { key, raw_value });
    }
    cur.skip_ws_and_comments()?;
    cur.expect_close_tag("plist")?;
    cur.skip_ws_and_comments()?;
    if !cur.is_eof() {
        return None;
    }
    Some(pairs)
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

    fn skip_ws_and_comments(&mut self) -> Option<()> {
        loop {
            self.skip_ws();
            if self.rest().starts_with("<!--") {
                let end = self.rest().find("-->")?;
                self.pos += end + 3;
            } else {
                break;
            }
        }
        Some(())
    }

    fn skip_prolog(&mut self) -> Option<()> {
        if self.rest().starts_with('\u{FEFF}') {
            self.pos += '\u{FEFF}'.len_utf8();
        }
        loop {
            self.skip_ws_and_comments()?;
            if self.rest().starts_with("<?") {
                let end = self.rest().find("?>")?;
                self.pos += end + 2;
            } else if self.rest().starts_with("<!DOCTYPE") {
                let end = self.rest().find('>')?;
                self.pos += end + 1;
            } else {
                break;
            }
        }
        Some(())
    }

    fn consume_self_closing(&mut self, tag: &str) -> bool {
        let saved = self.pos;
        if let Some((name, self_closing)) = self.parse_start_tag()
            && name == tag
            && self_closing
        {
            return true;
        }
        self.pos = saved;
        false
    }

    fn expect_open_tag(&mut self, expected: &str) -> Option<()> {
        let (name, self_closing) = self.parse_start_tag()?;
        (name == expected && !self_closing).then_some(())
    }

    fn consume_close_tag(&mut self, expected: &str) -> bool {
        let saved = self.pos;
        if self.expect_close_tag(expected).is_some() {
            return true;
        }
        self.pos = saved;
        false
    }

    fn expect_close_tag(&mut self, expected: &str) -> Option<()> {
        if !self.rest().starts_with("</") {
            return None;
        }
        let end = self.rest().find('>')?;
        let inner = self.rest()[2..end].trim();
        if inner != expected {
            return None;
        }
        self.pos += end + 1;
        Some(())
    }

    fn parse_start_tag(&mut self) -> Option<(&'a str, bool)> {
        if !self.rest().starts_with('<')
            || self.rest().starts_with("</")
            || self.rest().starts_with("<!")
            || self.rest().starts_with("<?")
        {
            return None;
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
            return None;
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
            return None;
        }
        self.pos += i + 1;
        Some((name, self_closing))
    }

    fn read_key_element(&mut self) -> Option<String> {
        self.expect_open_tag("key")?;
        let close = self.rest().find("</key>")?;
        let raw = &self.rest()[..close];
        if raw.contains('<') {
            return None;
        }
        self.pos += close + "</key>".len();
        xml_unescape(raw)
    }

    fn read_any_element(&mut self, depth: usize) -> Option<String> {
        if depth > 64 {
            return None;
        }
        let start = self.pos;
        let (name, self_closing) = self.parse_start_tag()?;
        if self_closing {
            return Some(self.s[start..self.pos].to_owned());
        }
        loop {
            if self.is_eof() {
                return None;
            }
            if self.rest().starts_with("</") {
                self.expect_close_tag(name)?;
                return Some(self.s[start..self.pos].to_owned());
            } else if self.rest().starts_with("<!--") {
                let end = self.rest().find("-->")?;
                self.pos += end + 3;
            } else if self.rest().starts_with('<') {
                let _ = self.read_any_element(depth + 1)?;
            } else {
                let next_lt = self.rest().find('<')?;
                self.pos += next_lt;
            }
        }
    }
}

fn xml_unescape(input: &str) -> Option<String> {
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(idx) = rest.find('&') {
        out.push_str(&rest[..idx]);
        rest = &rest[idx + 1..];
        let semi = rest.find(';')?;
        let entity = &rest[..semi];
        rest = &rest[semi + 1..];
        match entity {
            "amp" => out.push('&'),
            "lt" => out.push('<'),
            "gt" => out.push('>'),
            "quot" => out.push('"'),
            "apos" => out.push('\''),
            num if num.starts_with("#x") || num.starts_with("#X") => {
                let code = u32::from_str_radix(&num[2..], 16).ok()?;
                out.push(char::from_u32(code)?);
            }
            num if num.starts_with('#') => {
                let code = num[1..].parse::<u32>().ok()?;
                out.push(char::from_u32(code)?);
            }
            _ => return None,
        }
    }
    out.push_str(rest);
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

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
        let prefs = ClaudeExecutable::preference_file(dir.path());
        fs::create_dir_all(prefs.parent().unwrap()).unwrap();
        fs::write(
            &prefs,
            format!(
                "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n<plist version=\"1.0\"><dict><key>nested</key><dict><key>flag</key><integer>42</integer></dict><key>claudeExecutable</key><string>{}</string></dict></plist>\n",
                custom.display()
            ),
        )
        .unwrap();
        let found_pref = ClaudeExecutable::find(Some("/nonexistent"), None, dir.path());
        assert_eq!(found_pref.as_deref(), Some(custom.to_str().unwrap()));
    }

    #[test]
    fn launch_credential_maps_all_auth_kinds_and_sign_in() {
        let mut sub = Profile::new("claude-alpha", "/synthetic/alpha");
        sub.managed = true;

        for (kind, expected) in [
            (
                ProfileAuthKind::Subscription,
                LaunchCredential::ProfileLogin,
            ),
            (ProfileAuthKind::ApiKey, LaunchCredential::ApiKey),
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
            assert_eq!(LaunchCredential::for_profile(&p, false), expected);
            assert_eq!(
                LaunchCredential::for_profile(&p, true),
                LaunchCredential::ProfileLogin
            );
        }
    }
}
