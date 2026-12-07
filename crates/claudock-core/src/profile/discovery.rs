use super::{Profile, claude_profile_order};
use regex::Regex;
use std::collections::{HashMap, HashSet};
use std::fs::{self, OpenOptions};
use std::io::Read;
use std::path::Path;
use std::sync::OnceLock;

const MAX_DEPTH: usize = 12;
const MAX_READ_COUNT: usize = 64;
const MAX_TOTAL_BYTES: usize = 2_097_152;
const MAX_FILE_BYTES: usize = 524_288;

/// Discovers declared shell wrappers without executing any shell code.
/// Matches `Sources/UsageCore/ProfileDiscovery.swift` byte-for-byte.
pub struct ProfileDiscovery;

impl ProfileDiscovery {
    pub fn discover(home: impl AsRef<Path>) -> Vec<Profile> {
        let home_str = home.as_ref().to_string_lossy().into_owned();
        let mut reader = Reader {
            home: home_str.clone(),
            functions: HashMap::new(),
            aliases: HashMap::new(),
            active_files: HashSet::new(),
            read_count: 0,
            total_bytes: 0,
            default_issue: None,
        };
        for name in [".zshenv", ".zprofile", ".zshrc"] {
            let path = home.as_ref().join(name);
            reader.read(&path.to_string_lossy(), 0);
        }
        let mut profiles = reader.functions;
        for (k, v) in reader.aliases {
            profiles.insert(k, v);
        }
        let default_dir = if reader.default_issue.is_none() {
            home.as_ref().join(".claude").to_string_lossy().into_owned()
        } else {
            String::new()
        };
        let mut default_profile = Profile::new("claude", default_dir);
        default_profile.discovery_note = reader.default_issue;
        profiles.insert("claude".to_owned(), default_profile);

        let mut list: Vec<Profile> = profiles.into_values().collect();
        list.sort_by(claude_profile_order);
        list
    }
}

struct Reader {
    home: String,
    functions: HashMap<String, Profile>,
    aliases: HashMap<String, Profile>,
    active_files: HashSet<String>,
    read_count: usize,
    total_bytes: usize,
    default_issue: Option<String>,
}

impl Reader {
    fn read(&mut self, path: &str, depth: usize) {
        if depth > MAX_DEPTH
            || self.read_count >= MAX_READ_COUNT
            || self.total_bytes >= MAX_TOTAL_BYTES
        {
            return;
        }
        if is_sensitive_source(path) {
            return;
        }
        let Ok(canonical) = fs::canonicalize(path) else {
            return;
        };
        let canonical_str = canonical.to_string_lossy().into_owned();
        if is_sensitive_source(&canonical_str) || self.active_files.contains(&canonical_str) {
            return;
        }
        let Ok(meta) = fs::metadata(&canonical) else {
            return;
        };
        if !meta.is_file() {
            return;
        }
        let Ok(file) = OpenOptions::new().read(true).open(&canonical) else {
            return;
        };
        let mut data = Vec::new();
        if file
            .take((MAX_FILE_BYTES + 1) as u64)
            .read_to_end(&mut data)
            .is_err()
            || data.len() > MAX_FILE_BYTES
        {
            return;
        }
        let Ok(source) = String::from_utf8(data) else {
            return;
        };
        self.read_count += 1;
        self.total_bytes += source.len();
        self.active_files.insert(canonical_str.clone());

        let tokens = tokenize(&source);
        let mut index = 0usize;
        while index < tokens.len() {
            let is_export_arg = index > 0 && tokens[index - 1] == "export";
            if (is_command_position(&tokens, index) || is_export_arg)
                && (tokens[index].starts_with("CLAUDE_CONFIG_DIR=")
                    || tokens[index].starts_with("CLAUDE_SECURESTORAGE_CONFIG_DIR="))
            {
                self.default_issue = Some(
                    "The shell overrides Claude's default config or credential storage directory. Import this account with its explicit config folder."
                        .to_owned(),
                );
            }
            if !is_command_position(&tokens, index) {
                index += 1;
                continue;
            }
            if let Some(decl) = function_declaration(&tokens, index) {
                if is_profile_command(&decl.name) {
                    let p = self.profile(&decl.name, &decl.body);
                    self.functions.insert(decl.name, p);
                } else if decl.name == "claude"
                    && decl.body.iter().any(|t| {
                        t.starts_with("CLAUDE_CONFIG_DIR=")
                            || t.starts_with("CLAUDE_SECURESTORAGE_CONFIG_DIR=")
                            || t == "_claude-native"
                    })
                {
                    self.default_issue = Some(
                        "The default claude function overrides its config or credential storage directory. Import it with an explicit config folder."
                            .to_owned(),
                    );
                }
                index = decl.end;
                continue;
            }
            let token = tokens[index].as_str();
            if token == "alias" {
                let mut next = index + 1;
                while next < tokens.len() && !is_separator(&tokens[next]) {
                    if let Some((name, raw)) = tokens[next].split_once('=')
                        && is_profile_command(name)
                    {
                        if let Some(body) = literal(raw, &self.home) {
                            let body_tokens = tokenize(&body);
                            let p = self.profile(name, &body_tokens);
                            self.aliases.insert(name.to_owned(), p);
                        } else {
                            self.aliases
                                .insert(name.to_owned(), unresolved(name, false));
                        }
                    }
                    next += 1;
                }
                index = next;
                continue;
            }
            if matches!(token, "unalias" | "unfunction" | "unset") {
                let mut next = index + 1;
                let removes_functions = token == "unfunction"
                    || (token == "unset" && next < tokens.len() && tokens[next] == "-f");
                while next < tokens.len() && !is_separator(&tokens[next]) {
                    if token == "unalias" {
                        self.aliases.remove(&tokens[next]);
                    }
                    if removes_functions {
                        self.functions.remove(&tokens[next]);
                    }
                    next += 1;
                }
                index = next;
                continue;
            }
            if matches!(token, "source" | ".")
                && index + 1 < tokens.len()
                && let Some(target) = literal(&tokens[index + 1], &self.home)
                && !target.is_empty()
            {
                let source_path = if target.starts_with('/') {
                    target
                } else {
                    canonical
                        .parent()
                        .unwrap_or_else(|| Path::new("/"))
                        .join(&target)
                        .to_string_lossy()
                        .into_owned()
                };
                self.read(&source_path, depth + 1);
                index += 2;
                continue;
            }
            index += 1;
        }

        self.active_files.remove(&canonical_str);
    }

    fn profile(&self, command: &str, body: &[String]) -> Profile {
        let cloud_keys = [
            "CLAUDE_CODE_USE_VERTEX=",
            "CLAUDE_CODE_USE_BEDROCK=",
            "CLAUDE_CODE_USE_FOUNDRY=",
        ];
        let vertex = body.iter().enumerate().any(|(idx, token)| {
            cloud_keys.iter().any(|key| {
                if let Some(rest) = token.strip_prefix(key)
                    && is_assignment_position(body, idx)
                    && let Some(val) = literal(rest, &self.home)
                {
                    matches!(val.to_ascii_lowercase().as_str(), "1" | "true")
                } else {
                    false
                }
            })
        });
        if body
            .iter()
            .any(|t| t.starts_with("CLAUDE_SECURESTORAGE_CONFIG_DIR="))
        {
            let mut p = Profile::new(command, "");
            p.is_vertex = vertex;
            p.discovery_note = Some(
                "This wrapper overrides CLAUDE_SECURESTORAGE_CONFIG_DIR, which requires separate credential storage mapping and cannot be resolved safely."
                    .to_owned(),
            );
            return p;
        }

        let mut candidates: HashSet<String> = HashSet::new();
        let mut has_dynamic = false;
        for (idx, token) in body.iter().enumerate() {
            let path_token: Option<&str> = if let Some(rest) =
                token.strip_prefix("CLAUDE_CONFIG_DIR=")
                && is_assignment_position(body, idx)
            {
                Some(rest)
            } else if token == "_claude-native" && is_command_position(body, idx) {
                Some(body.get(idx + 1).map(String::as_str).unwrap_or(""))
            } else {
                None
            };
            if let Some(raw) = path_token {
                if let Some(path) = literal(raw, &self.home)
                    && path.starts_with('/')
                {
                    candidates.insert(path);
                } else {
                    has_dynamic = true;
                }
            }
        }
        if has_dynamic || candidates.len() != 1 {
            return unresolved(command, vertex);
        }
        let dir = candidates.into_iter().next().unwrap();
        let mut p = Profile::new(command, dir);
        p.is_vertex = vertex;
        p
    }
}

fn unresolved(command: &str, vertex: bool) -> Profile {
    let mut p = Profile::new(command, "");
    p.is_vertex = vertex;
    p.discovery_note = Some(
        "Config directory could not be resolved safely from this shell wrapper. Use a literal CLAUDE_CONFIG_DIR or _claude-native path."
            .to_owned(),
    );
    p
}

fn is_profile_command(name: &str) -> bool {
    name.starts_with("claude-")
        && name.len() > 7
        && name
            .chars()
            .all(|c| c.is_alphanumeric() || c == '_' || c == '-')
}

fn is_sensitive_source(path: &str) -> bool {
    static SENSITIVE_RE: OnceLock<Regex> = OnceLock::new();
    let re = SENSITIVE_RE.get_or_init(|| {
        Regex::new(r"(^|[-_.])(keys?|secrets?|credentials)([-_.]|$)").expect("valid regex")
    });
    path.split('/').any(|part| {
        let lower = part.to_ascii_lowercase();
        lower == ".env"
            || lower.starts_with(".env.")
            || lower.contains("private-env")
            || lower.contains("private_env")
            || re.is_match(&lower)
    })
}

fn is_separator(token: &str) -> bool {
    matches!(token, "\n" | ";" | "&&" | "||" | "|" | "&" | "}" | ")")
}

fn is_command_position(tokens: &[String], index: usize) -> bool {
    index == 0
        || is_separator(&tokens[index - 1])
        || matches!(
            tokens[index - 1].as_str(),
            "{" | "(" | "then" | "else" | "do"
        )
}

fn is_assignment_position(tokens: &[String], index: usize) -> bool {
    static ASSIGN_RE: OnceLock<Regex> = OnceLock::new();
    let re =
        ASSIGN_RE.get_or_init(|| Regex::new(r"^[A-Za-z_][A-Za-z0-9_]*=").expect("valid regex"));
    let mut start = index;
    while start > 0 && !is_command_position(tokens, start) {
        start -= 1;
    }
    if start == index || matches!(tokens[start].as_str(), "export" | "env") {
        return true;
    }
    tokens[start..index].iter().all(|t| re.is_match(t))
}

struct Declaration {
    name: String,
    body: Vec<String>,
    end: usize,
}

fn function_declaration(tokens: &[String], start: usize) -> Option<Declaration> {
    let mut index = start;
    let has_keyword = tokens[index] == "function";
    if has_keyword {
        index += 1;
    }
    if index >= tokens.len() {
        return None;
    }
    let name = &tokens[index];
    if name.is_empty()
        || !name
            .chars()
            .all(|c| c.is_alphanumeric() || c == '_' || c == '-')
    {
        return None;
    }
    index += 1;
    if index + 1 < tokens.len() && tokens[index] == "(" && tokens[index + 1] == ")" {
        index += 2;
    } else if !has_keyword {
        return None;
    }
    while index < tokens.len() && tokens[index] == "\n" {
        index += 1;
    }
    if index >= tokens.len() || (tokens[index] != "{" && tokens[index] != "(") {
        return None;
    }
    let opening = tokens[index].as_str();
    let closing = if opening == "{" { "}" } else { ")" };
    let body_start = index + 1;
    let mut depth = 1usize;
    index += 1;
    while index < tokens.len() {
        if tokens[index] == opening {
            depth += 1;
        } else if tokens[index] == closing {
            depth -= 1;
        }
        if depth == 0 {
            return Some(Declaration {
                name: name.clone(),
                body: tokens[body_start..index].to_vec(),
                end: index + 1,
            });
        }
        index += 1;
    }
    Some(Declaration {
        name: name.clone(),
        body: Vec::new(),
        end: tokens.len(),
    })
}

/// Decodes shell quotes and only `$HOME` / `${HOME}` / leading `~` expansions.
fn literal(raw: &str, home: &str) -> Option<String> {
    let chars: Vec<char> = raw.chars().collect();
    let mut result = String::new();
    let mut quote: Option<char> = None;
    let mut index = 0usize;
    while index < chars.len() {
        let ch = chars[index];
        if ch == '\'' && quote != Some('"') {
            quote = if quote == Some('\'') {
                None
            } else {
                Some('\'')
            };
            index += 1;
            continue;
        }
        if ch == '"' && quote != Some('\'') {
            quote = if quote == Some('"') { None } else { Some('"') };
            index += 1;
            continue;
        }
        if ch == '\\' && quote != Some('\'') {
            index += 1;
            if index >= chars.len() {
                return None;
            }
            let next = chars[index];
            if quote == Some('"') && !matches!(next, '$' | '`' | '"' | '\\' | '\n') {
                result.push('\\');
            }
            if next != '\n' {
                result.push(next);
            }
            index += 1;
            continue;
        }
        if ch == '$' && quote != Some('\'') {
            let rem: String = chars[index..].iter().collect();
            if rem.starts_with("${HOME}") {
                result.push_str(home);
                index += 7;
                continue;
            }
            if rem.starts_with("$HOME")
                && (index + 5 == chars.len() || !is_var_char(chars[index + 5]))
            {
                result.push_str(home);
                index += 5;
                continue;
            }
            return None;
        }
        if ch == '`' && quote != Some('\'') {
            return None;
        }
        if quote.is_none() && matches!(ch, '*' | '?' | '[' | ']') {
            return None;
        }
        if ch == '~' && index == 0 && quote.is_none() {
            if chars.len() > 1 && chars[1] != '/' {
                return None;
            }
            result.push_str(home);
        } else {
            result.push(ch);
        }
        index += 1;
    }
    quote.is_none().then_some(result)
}

fn is_var_char(ch: char) -> bool {
    ch.is_alphanumeric() || ch == '_'
}

fn tokenize(source: &str) -> Vec<String> {
    let chars: Vec<char> = source.chars().collect();
    let mut tokens: Vec<String> = Vec::new();
    let mut index = 0usize;
    let mut pending_heredocs: Vec<(String, bool)> = Vec::new();
    let mut expects_heredoc: Option<bool> = None;

    while index < chars.len() {
        let ch = chars[index];
        if matches!(ch, ' ' | '\t' | '\r') {
            index += 1;
            continue;
        }
        if ch == '\\' && index + 1 < chars.len() && chars[index + 1] == '\n' {
            index += 2;
            continue;
        }
        if ch == '#' {
            while index < chars.len() && chars[index] != '\n' {
                index += 1;
            }
            continue;
        }
        if ch == '\n' {
            tokens.push("\n".to_owned());
            index += 1;
            for (delimiter, strip_tabs) in pending_heredocs.drain(..) {
                while index < chars.len() {
                    let start = index;
                    while index < chars.len() && chars[index] != '\n' {
                        index += 1;
                    }
                    let mut line: String = chars[start..index].iter().collect();
                    if strip_tabs {
                        line = line.trim_start_matches('\t').to_owned();
                    }
                    if index < chars.len() {
                        index += 1;
                    }
                    if line == delimiter {
                        break;
                    }
                }
            }
            continue;
        }
        if matches!(ch, '{' | '}' | '(' | ')' | ';' | '&' | '|' | '<' | '>') {
            let mut sym = ch.to_string();
            index += 1;
            if index < chars.len() && chars[index] == ch && matches!(ch, '&' | '|' | '<' | '>') {
                sym.push(ch);
                index += 1;
            }
            if sym == "<<" && index < chars.len() && chars[index] == '<' {
                sym = "<<<".to_owned();
                index += 1;
            }
            if sym == "<<" && index < chars.len() && chars[index] == '-' {
                sym.push('-');
                index += 1;
            }
            if sym == "<<" || sym == "<<-" {
                expects_heredoc = Some(sym == "<<-");
            }
            tokens.push(sym);
            continue;
        }

        let start = index;
        let mut quote: Option<char> = None;
        let mut closers: Vec<char> = Vec::new();
        while index < chars.len() {
            let cur = chars[index];
            if cur == '\\' && quote != Some('\'') {
                index = (index + 2).min(chars.len());
                continue;
            }
            if cur == '\'' && quote != Some('"') && quote != Some('`') {
                quote = if quote == Some('\'') {
                    None
                } else {
                    Some('\'')
                };
                index += 1;
                continue;
            }
            if cur == '"' && quote != Some('\'') && quote != Some('`') {
                quote = if quote == Some('"') { None } else { Some('"') };
                index += 1;
                continue;
            }
            if cur == '`' && quote != Some('\'') {
                quote = if quote == Some('`') { None } else { Some('`') };
                index += 1;
                continue;
            }
            if cur == '$'
                && quote != Some('\'')
                && index + 1 < chars.len()
                && matches!(chars[index + 1], '(' | '{')
            {
                closers.push(if chars[index + 1] == '(' { ')' } else { '}' });
                index += 2;
                continue;
            }
            if closers.last() == Some(&cur) {
                closers.pop();
                index += 1;
                continue;
            }
            if quote.is_none()
                && closers.is_empty()
                && (cur.is_whitespace()
                    || matches!(cur, '{' | '}' | '(' | ')' | ';' | '&' | '|' | '<' | '>'))
            {
                break;
            }
            index += 1;
        }
        let token: String = chars[start..index].iter().collect();
        tokens.push(token.clone());
        if let Some(strip_tabs) = expects_heredoc.take() {
            let delimiter = token.replace(['\'', '"', '\\'], "");
            pending_heredocs.push((delimiter, strip_tabs));
        }
    }
    tokens
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn discovers_functions_aliases_native_includes_and_skips_sensitive() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path();
        let extra = home.join("profiles.zsh");
        let secret = home.join(".env.local");
        fs::write(
            &extra,
            r#"
function claude-work() {
  CLAUDE_CONFIG_DIR="$HOME/.claude-work" claude "$@"
}
claude-native() {
  _claude-native "${HOME}/.claude-native" "$@"
}
claude-vertex-old() {
  CLAUDE_CODE_USE_VERTEX=1 CLAUDE_CONFIG_DIR="$HOME/.claude-vx" claude "$@"
}
"#,
        )
        .unwrap();
        fs::write(
            &secret,
            "alias claude-secret='CLAUDE_CONFIG_DIR=/tmp/nope claude'\n",
        )
        .unwrap();
        fs::write(
            home.join(".zshrc"),
            r#"
source ./profiles.zsh
source "$HOME/.env.local"
alias claude-fast='CLAUDE_CONFIG_DIR=~/.claude-fast claude'
cat <<'EOF'
alias claude-heredoc='CLAUDE_CONFIG_DIR=/tmp/heredoc claude'
EOF
claude-dyn() {
  CLAUDE_CONFIG_DIR="$OTHER/dir" claude "$@"
}
"#,
        )
        .unwrap();

        let profiles = ProfileDiscovery::discover(home);
        let cmds: Vec<&str> = profiles.iter().map(|p| p.command.as_str()).collect();
        assert_eq!(
            cmds,
            vec![
                "claude",
                "claude-dyn",
                "claude-fast",
                "claude-native",
                "claude-vertex-old",
                "claude-work"
            ]
        );
        assert!(!cmds.contains(&"claude-secret"));
        assert!(!cmds.contains(&"claude-heredoc"));

        let by_cmd: HashMap<&str, &Profile> =
            profiles.iter().map(|p| (p.command.as_str(), p)).collect();
        assert_eq!(
            by_cmd["claude-work"].config_directory,
            home.join(".claude-work").to_string_lossy()
        );
        assert_eq!(
            by_cmd["claude-native"].config_directory,
            home.join(".claude-native").to_string_lossy()
        );
        assert_eq!(
            by_cmd["claude-fast"].config_directory,
            home.join(".claude-fast").to_string_lossy()
        );
        assert!(by_cmd["claude-vertex-old"].is_vertex);
        assert!(by_cmd["claude-dyn"].discovery_note.is_some());
        assert!(by_cmd["claude-dyn"].config_directory.is_empty());
    }
}
