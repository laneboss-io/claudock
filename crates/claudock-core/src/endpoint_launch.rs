use crate::launch::{CLEARED_ENVIRONMENT, read_bounded_regular};
use crate::profile::EndpointConfiguration;
use regex::Regex;
use serde::Deserialize;
use serde_json::{Map, Value, json};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::ffi::CString;
use std::fmt;
use std::fs::{self, File};
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::io::FromRawFd;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::{SystemTime, UNIX_EPOCH};
use unicode_normalization::UnicodeNormalization;
use uuid::Uuid;

pub const MODEL_VARIABLES: &[&str] = &[
    "ANTHROPIC_MODEL",
    "ANTHROPIC_DEFAULT_OPUS_MODEL",
    "ANTHROPIC_DEFAULT_SONNET_MODEL",
    "ANTHROPIC_DEFAULT_HAIKU_MODEL",
    "ANTHROPIC_DEFAULT_FABLE_MODEL",
    "ANTHROPIC_SMALL_FAST_MODEL",
    "CLAUDE_CODE_SUBAGENT_MODEL",
];

pub const OTHER_MODEL_VARIABLES: &[&str] = &[
    "ANTHROPIC_DEFAULT_MODEL",
    "CLAUDE_CODE_AUTO_MODE_MODEL",
    "CLAUDE_CODE_BG_CLASSIFIER_MODEL",
    "CLAUDE_CODE_WORKFLOW_SUBAGENT_MODEL",
    "ANTHROPIC_CUSTOM_MODEL_OPTION",
    "ANTHROPIC_CUSTOM_MODEL_OPTION_NAME",
    "ANTHROPIC_CUSTOM_MODEL_OPTION_DESCRIPTION",
    "ANTHROPIC_CUSTOM_MODEL_OPTION_SUPPORTED_CAPABILITIES",
    "CLAUDE_CODE_USE_GATEWAY",
    "CLAUDE_CODE_ENABLE_EXPERIMENTAL_ADVISOR_TOOL",
];

pub const UNPINNED_VARIABLES: &[&str] = &["CLAUDECODE", "ANTHROPIC_AUTH_TOKEN"];

pub const UNSUPPORTED_OPTIONS: &[&str] = &[
    "--project-config-root",
    "--managed-settings",
    "--forward-home-settings",
    "--deep-link-cwd-b64",
    "-w",
    "--worktree",
];

pub const MODEL_OPTIONS: &[&str] = &["--model", "--fallback-model", "--advisor"];

pub const ONE_MILLION_SWITCH: &str = "CLAUDE_CODE_DISABLE_1M_CONTEXT";
pub const UNREADABLE_SETTINGS: &str = "unreadable";

#[cfg(target_os = "macos")]
pub const MANAGED_SETTINGS_FILE: &str =
    "/Library/Application Support/ClaudeCode/managed-settings.json";
#[cfg(not(target_os = "macos"))]
pub const MANAGED_SETTINGS_FILE: &str = "/etc/claude-code/managed-settings.json";

#[cfg(target_os = "macos")]
pub const MANAGED_SETTINGS_DIRECTORY: &str =
    "/Library/Application Support/ClaudeCode/managed-settings.d";
#[cfg(not(target_os = "macos"))]
pub const MANAGED_SETTINGS_DIRECTORY: &str = "/etc/claude-code/managed-settings.d";

/// A settings file entry that would override Claudock's launch pins or telemetry capture.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SettingsOverride {
    pub file: String,
    pub key: String,
}

pub fn is_telemetry_key(key: &str) -> bool {
    key.starts_with("OTEL_") || key == "CLAUDE_CODE_ENABLE_TELEMETRY"
}

// ---------------------------------------------------------------------------
// Error types
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EndpointLaunchError {
    ModelNotAllowed { option: String, pinned: String },
    SettingsConflict(String),
    SettingsUnreadable,
    SettingsRepeated,
    UnsupportedOption(String),
}

impl EndpointLaunchError {
    pub fn code(&self) -> &'static str {
        match self {
            Self::ModelNotAllowed { .. } => "model_not_allowed",
            Self::SettingsConflict(_) => "settings_conflict",
            Self::SettingsUnreadable => "settings_unreadable",
            Self::SettingsRepeated => "settings_repeated",
            Self::UnsupportedOption(_) => "unsupported_option",
        }
    }
}

impl fmt::Display for EndpointLaunchError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ModelNotAllowed { option, pinned } => write!(
                f,
                "This profile is pinned to the model {pinned}; {option} can name only that model."
            ),
            Self::SettingsConflict(key) => {
                write!(
                    f,
                    "--settings sets {key}, which this endpoint profile pins."
                )
            }
            Self::SettingsUnreadable => f.write_str(
                "--settings must be a JSON object, or the path of a readable file that holds one.",
            ),
            Self::SettingsRepeated => {
                f.write_str("Pass --settings once; Claude Code would keep only the last one.")
            }
            Self::UnsupportedOption(option) => write!(
                f,
                "{option} is not supported for endpoint profiles: Claudock cannot check the settings it points Claude Code to."
            ),
        }
    }
}

impl std::error::Error for EndpointLaunchError {}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EndpointSessionError {
    Unreadable(String),
}

impl fmt::Display for EndpointSessionError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unreadable(path) => write!(
                f,
                "Could not read the session {path} to check which models replied in it."
            ),
        }
    }
}

impl std::error::Error for EndpointSessionError {}

// ---------------------------------------------------------------------------
// EndpointLaunch (`Sources/UsageCore/Endpoint.swift`)
// ---------------------------------------------------------------------------

pub struct EndpointLaunch;

impl EndpointLaunch {
    pub const UNREADABLE_SETTINGS: &'static str = UNREADABLE_SETTINGS;

    /// Refuses `--model`, `--fallback-model`, `--advisor` (and `=` forms, including after `--`)
    /// unless every named model matches the pinned model.
    pub fn check_model_arguments(
        arguments: &[String],
        configuration: &EndpointConfiguration,
    ) -> Result<(), EndpointLaunchError> {
        let mut index = 0usize;
        while index < arguments.len() {
            for option in MODEL_OPTIONS {
                let value: &str;
                if arguments[index] == *option {
                    if index + 1 >= arguments.len() {
                        break;
                    }
                    index += 1;
                    value = &arguments[index];
                } else if let Some(rest) = arguments[index]
                    .strip_prefix(option)
                    .and_then(|s| s.strip_prefix('='))
                {
                    value = rest;
                } else {
                    continue;
                }
                let ok = if *option == "--fallback-model" {
                    value.split(',').all(|m| m == configuration.model)
                } else {
                    value == configuration.model
                };
                if !ok {
                    return Err(EndpointLaunchError::ModelNotAllowed {
                        option: (*option).to_owned(),
                        pinned: configuration.model.clone(),
                    });
                }
                break;
            }
            index += 1;
        }
        Ok(())
    }

    /// Variables `--settings` pins in its `env` object (no secret key!).
    pub fn settings_environment(
        configuration: &EndpointConfiguration,
        config_directory: &str,
    ) -> BTreeMap<String, String> {
        let mut result = BTreeMap::new();
        for name in CLEARED_ENVIRONMENT
            .iter()
            .chain(OTHER_MODEL_VARIABLES.iter())
        {
            if !UNPINNED_VARIABLES.contains(name) {
                result.insert((*name).to_owned(), String::new());
            }
        }
        result.insert("CLAUDE_CONFIG_DIR".to_owned(), config_directory.to_owned());
        result.insert(
            "ANTHROPIC_BASE_URL".to_owned(),
            configuration.base_url.clone(),
        );
        result.insert(
            "CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC".to_owned(),
            "1".to_owned(),
        );
        result.insert(
            "DISABLE_NON_ESSENTIAL_MODEL_CALLS".to_owned(),
            "1".to_owned(),
        );
        result.insert(
            ONE_MILLION_SWITCH.to_owned(),
            if configuration.is_one_million_tokens() {
                String::new()
            } else {
                "1".to_owned()
            },
        );
        result.insert(
            "CLAUDE_CODE_DISABLE_ADVISOR_TOOL".to_owned(),
            "1".to_owned(),
        );
        for name in MODEL_VARIABLES {
            result.insert((*name).to_owned(), configuration.model.clone());
        }
        result
    }

    /// Builds the process environment for an endpoint launch on top of `LaunchCommand::environment`.
    pub fn environment(
        isolated: &BTreeMap<String, String>,
        configuration: &EndpointConfiguration,
        key: &str,
    ) -> BTreeMap<String, String> {
        let mut result: BTreeMap<String, String> = isolated
            .iter()
            .filter(|(k, _)| !is_telemetry_key(k))
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        let config_dir = isolated
            .get("CLAUDE_CONFIG_DIR")
            .map(String::as_str)
            .unwrap_or("");
        for (name, value) in Self::settings_environment(configuration, config_dir) {
            if value.is_empty() {
                result.remove(&name);
            } else {
                result.insert(name, value);
            }
        }
        result.insert("ANTHROPIC_AUTH_TOKEN".to_owned(), key.to_owned());
        result
    }

    /// Builds the pinned `--settings` JSON string (without any secret key), optionally merging
    /// a user's validated `--settings` object.
    pub fn settings_json(
        configuration: &EndpointConfiguration,
        config_directory: &str,
        merging: Option<&Map<String, Value>>,
    ) -> Result<String, EndpointLaunchError> {
        let mut object = merging.cloned().unwrap_or_default();
        refuse_conflicts(&object, configuration, config_directory)?;
        let mut env_obj = match object.get("env").and_then(Value::as_object) {
            Some(existing) => existing.clone(),
            None => Map::new(),
        };
        for (name, value) in Self::settings_environment(configuration, config_directory) {
            env_obj.insert(name, Value::String(value));
        }
        object.insert("env".to_owned(), Value::Object(env_obj));
        object.insert("apiKeyHelper".to_owned(), Value::String(String::new()));
        object.insert(
            "availableModels".to_owned(),
            json!([configuration.base_model()]),
        );
        if let Some(behaves_as) = &configuration.behaves_as {
            object.insert(
                "modelPicker".to_owned(),
                json!({
                    "replaceBuiltInOptions": true,
                    "options": [{
                        "model": configuration.model,
                        "label": configuration.model,
                        "description": format!("Pinned by Claudock · {}", configuration.host()),
                        "behavesAs": behaves_as,
                    }]
                }),
            );
        }
        let sorted = sort_json_value(Value::Object(object));
        serde_json::to_string(&sorted).map_err(|_| EndpointLaunchError::SettingsUnreadable)
    }

    /// Validates `--settings` / unsupported options and prepends `--settings <JSON>` to `arguments`.
    pub fn arguments(
        arguments: &[String],
        configuration: &EndpointConfiguration,
        config_directory: &str,
        working_directory: &str,
    ) -> Result<Vec<String>, EndpointLaunchError> {
        let options = ClaudeCommandLine::options(arguments);
        if let Some(opt) = options
            .iter()
            .find(|o| UNSUPPORTED_OPTIONS.contains(&o.name.as_str()))
        {
            return Err(EndpointLaunchError::UnsupportedOption(opt.name.clone()));
        }
        let given: Vec<&ClaudeOption> = options.iter().filter(|o| o.name == "--settings").collect();
        if given.len() > 1 {
            return Err(EndpointLaunchError::SettingsRepeated);
        }
        let mut rest = arguments.to_vec();
        let mut user: Option<Map<String, Value>> = None;
        if let Some(opt) = given.first() {
            let Some(val) = opt.value.as_deref() else {
                return Err(EndpointLaunchError::SettingsUnreadable);
            };
            user = Some(read_user_settings(val, working_directory)?);
            let mut to_remove = opt.indices.clone();
            to_remove.sort_unstable_by(|a, b| b.cmp(a));
            to_remove.dedup();
            for idx in to_remove {
                if idx < rest.len() {
                    rest.remove(idx);
                }
            }
        }
        let settings = Self::settings_json(configuration, config_directory, user.as_ref())?;
        let mut out = Vec::with_capacity(rest.len() + 2);
        out.push("--settings".to_owned());
        out.push(settings);
        out.extend(rest);
        Ok(out)
    }

    pub fn managed_preferences_files() -> Vec<String> {
        #[cfg(target_os = "macos")]
        {
            let name = "com.anthropic.claudecode.plist";
            let user = current_username();
            let mut out = Vec::new();
            if !user.is_empty() {
                out.push(format!("/Library/Managed Preferences/{user}/{name}"));
            }
            out.push(format!("/Library/Managed Preferences/{name}"));
            out
        }
        #[cfg(not(target_os = "macos"))]
        {
            Vec::new()
        }
    }

    /// Checks project, git-root/worktree local, managed, drop-in, and MDM preference files
    /// that would override the endpoint pins.
    pub fn overriding_settings(
        configuration: &EndpointConfiguration,
        config_directory: &str,
        working_directory: &str,
        home: &str,
    ) -> Vec<SettingsOverride> {
        Self::overriding_settings_with(
            configuration,
            config_directory,
            working_directory,
            &[MANAGED_SETTINGS_FILE.to_owned()],
            MANAGED_SETTINGS_DIRECTORY,
            &Self::managed_preferences_files(),
            home,
        )
    }

    pub fn overriding_settings_with(
        configuration: &EndpointConfiguration,
        config_directory: &str,
        working_directory: &str,
        managed_settings: &[String],
        managed_directory: &str,
        managed_preferences: &[String],
        home: &str,
    ) -> Vec<SettingsOverride> {
        let mut drop_ins: Vec<String> = fs::read_dir(managed_directory)
            .ok()
            .into_iter()
            .flatten()
            .filter_map(|e| e.ok())
            .filter_map(|e| {
                let name = e.file_name().to_str()?.to_owned();
                name.ends_with(".json")
                    .then(|| format!("{managed_directory}/{name}"))
            })
            .collect();
        drop_ins.sort();

        let folders = local_settings_folders(working_directory, home);
        let mut candidates: Vec<(String, bool, bool)> = Vec::new();
        if let Some(first) = folders.first() {
            candidates.push((format!("{first}/.claude/settings.json"), false, false));
        }
        for folder in &folders {
            candidates.push((
                format!("{folder}/.claude/settings.local.json"),
                false,
                false,
            ));
        }
        for file in managed_settings.iter().chain(drop_ins.iter()) {
            candidates.push((file.clone(), true, false));
        }
        for file in managed_preferences {
            candidates.push((file.clone(), true, true));
        }

        let mut overrides = Vec::new();
        for (file, outranks, is_plist) in candidates {
            let Ok(meta) = fs::metadata(&file) else {
                continue;
            };
            if !meta.is_file() {
                continue;
            }
            let Some(contents) = read_bounded_regular(Path::new(&file), 4_194_304) else {
                overrides.push(SettingsOverride {
                    file,
                    key: UNREADABLE_SETTINGS.to_owned(),
                });
                continue;
            };
            let json_bytes = if is_plist {
                match preferences_plist_to_json(&contents) {
                    Some(bytes) => bytes,
                    None => {
                        overrides.push(SettingsOverride {
                            file,
                            key: UNREADABLE_SETTINGS.to_owned(),
                        });
                        continue;
                    }
                }
            } else {
                contents
            };
            let Some(object) = parse_strict_settings_object(&json_bytes) else {
                overrides.push(SettingsOverride {
                    file,
                    key: UNREADABLE_SETTINGS.to_owned(),
                });
                continue;
            };
            let conflict = if outranks {
                match refuse_conflicts(&object, configuration, config_directory) {
                    Ok(()) => None,
                    Err(EndpointLaunchError::SettingsConflict(key)) => Some(key),
                    Err(_) => Some(UNREADABLE_SETTINGS.to_owned()),
                }
            } else {
                project_conflict(&object, configuration)
            };
            if let Some(key) = conflict {
                overrides.push(SettingsOverride { file, key });
            }
        }
        overrides
    }
}

fn read_user_settings(
    value: &str,
    working_directory: &str,
) -> Result<Map<String, Value>, EndpointLaunchError> {
    let trimmed = value.trim();
    let data = if trimmed.starts_with('{') && trimmed.ends_with('}') {
        trimmed.as_bytes().to_vec()
    } else if !trimmed.is_empty() {
        let path = if trimmed.starts_with('/') {
            PathBuf::from(trimmed)
        } else {
            Path::new(working_directory).join(trimmed)
        };
        read_bounded_regular(&path, 1_048_576).ok_or(EndpointLaunchError::SettingsUnreadable)?
    } else {
        return Err(EndpointLaunchError::SettingsUnreadable);
    };
    if !StrictJSON::is_valid(&data) {
        return Err(EndpointLaunchError::SettingsUnreadable);
    }
    let val: Value =
        serde_json::from_slice(&data).map_err(|_| EndpointLaunchError::SettingsUnreadable)?;
    match val {
        Value::Object(map) => Ok(map),
        _ => Err(EndpointLaunchError::SettingsUnreadable),
    }
}

fn parse_strict_settings_object(data: &[u8]) -> Option<Map<String, Value>> {
    if let Ok(text) = std::str::from_utf8(data)
        && text
            .trim_matches(|c: char| c.is_whitespace() || c == '\u{FEFF}')
            .is_empty()
    {
        return Some(Map::new());
    }
    if !StrictJSON::is_valid(data) {
        return None;
    }
    match serde_json::from_slice::<Value>(data).ok()? {
        Value::Object(map) => Some(map),
        _ => None,
    }
}

#[cfg(target_os = "macos")]
fn preferences_plist_to_json(data: &[u8]) -> Option<Vec<u8>> {
    use std::io::Write;
    use std::process::{Command, Stdio};
    let mut child = Command::new("/usr/bin/plutil")
        .args(["-convert", "json", "-o", "-", "-"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    if let Some(mut stdin) = child.stdin.take() {
        let _ = stdin.write_all(data);
    }
    let output = child.wait_with_output().ok()?;
    if !output.status.success() || output.stdout.len() > 4_194_304 {
        return None;
    }
    Some(output.stdout)
}

#[cfg(not(target_os = "macos"))]
fn preferences_plist_to_json(_data: &[u8]) -> Option<Vec<u8>> {
    None
}

#[cfg(target_os = "macos")]
fn current_username() -> String {
    let euid = unsafe { libc::geteuid() };
    let pw = unsafe { libc::getpwuid(euid) };
    if !pw.is_null() && !unsafe { (*pw).pw_name }.is_null() {
        let cstr = unsafe { std::ffi::CStr::from_ptr((*pw).pw_name) };
        if let Ok(s) = cstr.to_str() {
            return s.to_owned();
        }
    }
    std::env::var("USER").unwrap_or_default()
}

fn extract_models(value: &Value) -> Option<Vec<&str>> {
    if let Some(s) = value.as_str() {
        return Some(vec![s]);
    }
    let arr = value.as_array()?;
    let mut out = Vec::with_capacity(arr.len());
    for item in arr {
        out.push(item.as_str()?);
    }
    Some(out)
}

fn project_conflict(
    object: &Map<String, Value>,
    configuration: &EndpointConfiguration,
) -> Option<String> {
    let allowed = [configuration.model.as_str(), configuration.base_model()];
    if let Some(env_obj) = object.get("env").and_then(Value::as_object)
        && let Some(token) = env_obj.get("ANTHROPIC_AUTH_TOKEN")
        && token.as_str() != Some("")
    {
        return Some("env.ANTHROPIC_AUTH_TOKEN".to_owned());
    }
    if let Some(val) = object.get("availableModels") {
        let ok = val.is_array()
            && extract_models(val).is_some_and(|list| list.iter().all(|m| allowed.contains(m)));
        if !ok {
            return Some("availableModels".to_owned());
        }
    }
    if let Some(val) = object.get("fallbackModel") {
        let ok =
            extract_models(val).is_some_and(|list| list.iter().all(|m| *m == configuration.model));
        if !ok {
            return Some("fallbackModel".to_owned());
        }
    }
    if object.contains_key("modelOverrides") {
        return Some("modelOverrides".to_owned());
    }
    None
}

fn refuse_conflicts(
    object: &Map<String, Value>,
    configuration: &EndpointConfiguration,
    config_directory: &str,
) -> Result<(), EndpointLaunchError> {
    let pinned = configuration.model.as_str();
    let base = configuration.base_model();
    if let Some(val) = object.get("model")
        && extract_models(val) != Some(vec![pinned])
    {
        return Err(EndpointLaunchError::SettingsConflict("model".to_owned()));
    }
    if let Some(val) = object.get("availableModels") {
        let ok = val.is_array()
            && extract_models(val)
                .is_some_and(|list| list.iter().all(|m| *m == pinned || *m == base));
        if !ok {
            return Err(EndpointLaunchError::SettingsConflict(
                "availableModels".to_owned(),
            ));
        }
    }
    if let Some(val) = object.get("fallbackModel") {
        let ok = extract_models(val).is_some_and(|list| list.iter().all(|m| *m == pinned));
        if !ok {
            return Err(EndpointLaunchError::SettingsConflict(
                "fallbackModel".to_owned(),
            ));
        }
    }
    if let Some(val) = object.get("advisorModel")
        && extract_models(val) != Some(vec![pinned])
    {
        return Err(EndpointLaunchError::SettingsConflict(
            "advisorModel".to_owned(),
        ));
    }
    for key in ["modelOverrides", "modelPicker"] {
        if object.contains_key(key) {
            return Err(EndpointLaunchError::SettingsConflict(key.to_owned()));
        }
    }
    if let Some(helper) = object.get("apiKeyHelper")
        && helper.as_str() != Some("")
    {
        return Err(EndpointLaunchError::SettingsConflict(
            "apiKeyHelper".to_owned(),
        ));
    }
    let Some(env_val) = object.get("env") else {
        return Ok(());
    };
    let Some(env_obj) = env_val.as_object() else {
        return Err(EndpointLaunchError::SettingsConflict("env".to_owned()));
    };
    let pinned_env = EndpointLaunch::settings_environment(configuration, config_directory);
    let mut keys: Vec<&String> = env_obj.keys().collect();
    keys.sort();
    for name in keys {
        let val = &env_obj[name];
        if let Some(expected) = pinned_env.get(name) {
            if val.as_str() != Some(expected.as_str()) {
                return Err(EndpointLaunchError::SettingsConflict(format!("env.{name}")));
            }
        } else if CLEARED_ENVIRONMENT.contains(&name.as_str()) && val.as_str() != Some("") {
            return Err(EndpointLaunchError::SettingsConflict(format!("env.{name}")));
        }
    }
    Ok(())
}

fn sort_json_value(val: Value) -> Value {
    match val {
        Value::Object(map) => {
            let mut sorted = BTreeMap::new();
            for (k, v) in map {
                sorted.insert(k, sort_json_value(v));
            }
            let mut out = Map::new();
            for (k, v) in sorted {
                out.insert(k, v);
            }
            Value::Object(out)
        }
        Value::Array(items) => Value::Array(items.into_iter().map(sort_json_value).collect()),
        other => other,
    }
}

pub(crate) fn local_settings_folders(working_directory: &str, home: &str) -> Vec<String> {
    let start = resolve_lexical(working_directory, "/");
    let Some(root) = git_root(&start) else {
        return vec![start];
    };
    let home_real = real_path_or_self(home);
    let mut folders = vec![start];
    for candidate in [Some(root.clone()), main_checkout(&root)]
        .into_iter()
        .flatten()
    {
        if real_path_or_self(&candidate) != home_real && !folders.contains(&candidate) {
            folders.push(candidate);
        }
    }
    folders
}

fn git_root(folder: &str) -> Option<String> {
    let mut current = folder.to_owned();
    loop {
        let entry = if current == "/" {
            "/.git".to_owned()
        } else {
            format!("{current}/.git")
        };
        if let Ok(lmeta) = fs::symlink_metadata(&entry) {
            let valid = if lmeta.file_type().is_symlink() {
                fs::metadata(&entry).is_ok_and(|m| m.is_dir() || m.is_file())
            } else {
                lmeta.is_dir() || lmeta.is_file()
            };
            if valid {
                return Some(current);
            }
        }
        let parent = Path::new(&current)
            .parent()
            .and_then(|p| p.to_str())
            .unwrap_or("");
        if parent.is_empty() || parent == current {
            return None;
        }
        current = parent.to_owned();
    }
}

fn main_checkout(root: &str) -> Option<String> {
    let read_text = |file: &str| -> Option<String> {
        let meta = fs::metadata(file).ok()?;
        if !meta.is_file() {
            return None;
        }
        let data = read_bounded_regular(Path::new(file), 65_536)?;
        Some(String::from_utf8_lossy(&data).trim().to_owned())
    };
    let pointer = read_text(&format!("{root}/.git"))?;
    let rest = pointer.strip_prefix("gitdir:")?.trim();
    let git_folder = resolve_lexical(rest, root);
    let common_raw = read_text(&format!("{git_folder}/commondir"))?;
    let common = resolve_lexical(&common_raw, &git_folder);
    let common_path = Path::new(&common);
    if common_path.file_name().and_then(|s| s.to_str()) == Some(".git") {
        common_path
            .parent()
            .and_then(|p| p.to_str())
            .map(str::to_owned)
    } else {
        Some(common)
    }
}

fn resolve_lexical(path: &str, base: &str) -> String {
    let combined = if path.starts_with('/') {
        path.to_owned()
    } else {
        format!("{base}/{path}")
    };
    let mut parts: Vec<&str> = Vec::new();
    for part in combined.split('/') {
        if part.is_empty() || part == "." {
            continue;
        }
        if part == ".." {
            parts.pop();
        } else {
            parts.push(part);
        }
    }
    format!("/{}", parts.join("/"))
}

fn real_path_or_self(path: &str) -> String {
    fs::canonicalize(path)
        .ok()
        .and_then(|p| p.into_os_string().into_string().ok())
        .unwrap_or_else(|| path.to_owned())
}

// ---------------------------------------------------------------------------
// Strict RFC 8259 JSON validator (no duplicate object keys, max depth 256)
// ---------------------------------------------------------------------------

pub struct StrictJSON;

impl StrictJSON {
    pub const MAXIMUM_DEPTH: usize = 256;

    pub fn is_valid(data: &[u8]) -> bool {
        let bytes = data.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(data);
        let mut scanner = JsonScanner {
            bytes,
            index: 0,
            depth: 0,
        };
        scanner.document()
    }
}

struct JsonScanner<'a> {
    bytes: &'a [u8],
    index: usize,
    depth: usize,
}

impl<'a> JsonScanner<'a> {
    fn next(&self) -> Option<u8> {
        self.bytes.get(self.index).copied()
    }

    fn skip_ws(&mut self) {
        while let Some(b) = self.next() {
            if matches!(b, b' ' | b'\t' | b'\n' | b'\r') {
                self.index += 1;
            } else {
                break;
            }
        }
    }

    fn take(&mut self, expected: u8) -> bool {
        self.skip_ws();
        if self.next() == Some(expected) {
            self.index += 1;
            true
        } else {
            false
        }
    }

    fn document(&mut self) -> bool {
        if !self.value() {
            return false;
        }
        self.skip_ws();
        self.index == self.bytes.len()
    }

    fn value(&mut self) -> bool {
        self.skip_ws();
        match self.next() {
            Some(b'{') => self.container(b'}', true),
            Some(b'[') => self.container(b']', false),
            Some(b'"') => self.string().is_some(),
            Some(b't') => self.literal(b"true"),
            Some(b'f') => self.literal(b"false"),
            Some(b'n') => self.literal(b"null"),
            _ => self.number(),
        }
    }

    fn container(&mut self, closing: u8, named: bool) -> bool {
        self.depth += 1;
        if self.depth > StrictJSON::MAXIMUM_DEPTH {
            self.depth -= 1;
            return false;
        }
        self.index += 1;
        if self.take(closing) {
            self.depth -= 1;
            return true;
        }
        let mut names: HashSet<String> = HashSet::new();
        loop {
            if named {
                self.skip_ws();
                let Some(units) = self.string() else {
                    self.depth -= 1;
                    return false;
                };
                let normalized: String = String::from_utf16_lossy(&units).nfc().collect();
                if !names.insert(normalized) || !self.take(b':') {
                    self.depth -= 1;
                    return false;
                }
            }
            if !self.value() {
                self.depth -= 1;
                return false;
            }
            if !self.take(b',') {
                break;
            }
        }
        let ok = self.take(closing);
        self.depth -= 1;
        ok
    }

    fn string(&mut self) -> Option<Vec<u16>> {
        if self.next() != Some(b'"') {
            return None;
        }
        self.index += 1;
        let mut units: Vec<u16> = Vec::new();
        let mut run: Vec<u8> = Vec::new();
        let flush = |run: &mut Vec<u8>, units: &mut Vec<u16>| -> Option<()> {
            if !run.is_empty() {
                let s = std::str::from_utf8(run).ok()?;
                units.extend(s.encode_utf16());
                run.clear();
            }
            Some(())
        };
        while let Some(b) = self.next() {
            self.index += 1;
            match b {
                b'"' => {
                    flush(&mut run, &mut units)?;
                    return Some(units);
                }
                b'\\' => {
                    let escaped = self.next()?;
                    self.index += 1;
                    flush(&mut run, &mut units)?;
                    match escaped {
                        b'"' | b'\\' | b'/' => units.push(u16::from(escaped)),
                        b'b' => units.push(0x08),
                        b'f' => units.push(0x0C),
                        b'n' => units.push(0x0A),
                        b'r' => units.push(0x0D),
                        b't' => units.push(0x09),
                        b'u' => {
                            if self.index + 4 > self.bytes.len() {
                                return None;
                            }
                            let slice = &self.bytes[self.index..self.index + 4];
                            if !slice.iter().all(|c| c.is_ascii_hexdigit()) {
                                return None;
                            }
                            let hex = std::str::from_utf8(slice).ok()?;
                            let unit = u16::from_str_radix(hex, 16).ok()?;
                            self.index += 4;
                            units.push(unit);
                        }
                        _ => return None,
                    }
                }
                0x00..=0x1F => return None,
                other => run.push(other),
            }
        }
        None
    }

    fn literal(&mut self, word: &[u8]) -> bool {
        if self.bytes[self.index..].starts_with(word) {
            self.index += word.len();
            true
        } else {
            false
        }
    }

    fn number(&mut self) -> bool {
        let count_digits = |this: &mut Self| -> usize {
            let start = this.index;
            while let Some(b) = this.next() {
                if b.is_ascii_digit() {
                    this.index += 1;
                } else {
                    break;
                }
            }
            this.index - start
        };
        if self.next() == Some(b'-') {
            self.index += 1;
        }
        if self.next() == Some(b'0') {
            self.index += 1;
        } else if count_digits(self) == 0 {
            return false;
        }
        if self.next() == Some(b'.') {
            self.index += 1;
            if count_digits(self) == 0 {
                return false;
            }
        }
        if matches!(self.next(), Some(b'e' | b'E')) {
            self.index += 1;
            if matches!(self.next(), Some(b'+' | b'-')) {
                self.index += 1;
            }
            if count_digits(self) == 0 {
                return false;
            }
        }
        true
    }
}

// ---------------------------------------------------------------------------
// ClaudeCommandLine (Commander option parser matching Claude Code 2.1.296)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Arity {
    Flag,
    Required,
    Optional,
    Variadic,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClaudeOption {
    pub name: String,
    pub value: Option<String>,
    pub indices: Vec<usize>,
}

pub struct ClaudeCommandLine;

impl ClaudeCommandLine {
    fn arities() -> &'static HashMap<&'static str, Arity> {
        static TABLE: OnceLock<HashMap<&'static str, Arity>> = OnceLock::new();
        TABLE.get_or_init(|| {
            let mut table = HashMap::new();
            let flags = [
                "--no-session-persistence",
                "-h",
                "--help",
                "--verbose",
                "-p",
                "--print",
                "--bare",
                "--safe-mode",
                "--init",
                "--init-only",
                "--maintenance",
                "--include-hook-events",
                "--include-partial-messages",
                "--forward-subagent-text",
                "--session-mirror",
                "--await-claim",
                "--await-initialize",
                "--dangerously-skip-permissions",
                "--allow-dangerously-skip-permissions",
                "--replay-user-messages",
                "--enable-auth-status",
                "--restricted",
                "--exclude-dynamic-system-prompt-sections",
                "-c",
                "--continue",
                "--fork-session",
                "--deep-link-origin",
                "--reply-on-resume",
                "--ide",
                "--desktop",
                "--strict-mcp-config",
                "--disable-slash-commands",
                "--chrome",
                "--no-chrome",
                "--tmux",
                "--enable-auto-mode",
                "--bg",
                "--background",
                "--brief",
                "--ax-screen-reader",
                "--plan-mode-required",
                "-v",
                "--version",
            ];
            let optional = [
                "-d",
                "--debug",
                "--prompt-suggestions",
                "-r",
                "--resume",
                "--from-pr",
                "-w",
                "--worktree",
                "--teleport",
                "--cloud",
                "--remote",
                "--remote-control",
                "--rc",
            ];
            let variadic = [
                "--allowedTools",
                "--allowed-tools",
                "--tools",
                "--disallowedTools",
                "--disallowed-tools",
                "--mcp-config",
                "--betas",
                "--add-dir",
                "--file",
                "--channels",
                "--dangerously-load-development-channels",
            ];
            let required = [
                "--debug-file",
                "--output-format",
                "--json-schema",
                "--input-format",
                "--thinking",
                "--thinking-display",
                "--max-thinking-tokens",
                "--max-turns",
                "--max-budget-usd",
                "--task-budget",
                "--permission-prompt-tool",
                "--permission-prompts",
                "--system-prompt",
                "--system-prompt-file",
                "--append-system-prompt",
                "--append-system-prompt-file",
                "--system-prompt-snapshot",
                "--append-subagent-system-prompt",
                "--append-subagent-system-prompt-file",
                "--plan-mode-instructions",
                "--permission-mode",
                "--inherit-permission-mode",
                "--watch-artifact",
                "--watch-artifact-no-autoreact",
                "--prefill",
                "--deep-link-repo",
                "--deep-link-last-fetch",
                "--prefill-b64",
                "--deep-link-cwd-b64",
                "--resume-session-at",
                "--resume-drops-turn",
                "--rewind-files",
                "--model",
                "--effort",
                "--agent",
                "--fallback-model",
                "--workload",
                "--settings",
                "--client-data-url",
                "--managed-settings",
                "--project-config-root",
                "--session-id",
                "-n",
                "--name",
                "--agents",
                "--setting-sources",
                "--plugin-dir",
                "--plugin-dir-no-mcp",
                "--plugin-url",
                "--advisor",
                "--autocompact",
                "--proactivity",
                "--messaging-socket-path",
                "--agent-id",
                "--agent-name",
                "--team-name",
                "--agent-color",
                "--parent-session-id",
                "--teammate-mode",
                "--agent-type",
                "--sdk-url",
                "--forward-home-settings",
                "--attach-serve",
                "--environment",
                "--pool",
                "--correlation-id",
                "--ref",
                "--on-branch",
                "--remote-control-session-name-prefix",
            ];
            for name in flags {
                table.insert(name, Arity::Flag);
            }
            for name in optional {
                table.insert(name, Arity::Optional);
            }
            for name in variadic {
                table.insert(name, Arity::Variadic);
            }
            for name in required {
                table.insert(name, Arity::Required);
            }
            table
        })
    }

    pub fn options(arguments: &[String]) -> Vec<ClaudeOption> {
        let arities = Self::arities();
        let maybe_option = |arg: &str| arg.len() > 1 && arg.starts_with('-');
        let mut pending: Vec<(String, usize)> = arguments
            .iter()
            .enumerate()
            .map(|(i, s)| (s.clone(), i))
            .collect();
        let mut cursor = 0usize;
        let mut variadic = false;
        let mut result: Vec<ClaudeOption> = Vec::new();

        while cursor < pending.len() {
            let (argument, index) = pending[cursor].clone();
            cursor += 1;
            if argument == "--" {
                break;
            }
            if variadic && !maybe_option(&argument) {
                continue;
            }
            variadic = false;
            if maybe_option(&argument)
                && let Some(&arity) = arities.get(argument.as_str())
            {
                match arity {
                    Arity::Flag => result.push(ClaudeOption {
                        name: argument,
                        value: None,
                        indices: vec![index],
                    }),
                    Arity::Required | Arity::Variadic => {
                        if cursor < pending.len() {
                            let (val, val_idx) = pending[cursor].clone();
                            cursor += 1;
                            result.push(ClaudeOption {
                                name: argument,
                                value: Some(val),
                                indices: vec![index, val_idx],
                            });
                        } else {
                            result.push(ClaudeOption {
                                name: argument,
                                value: None,
                                indices: vec![index],
                            });
                        }
                        variadic = arity == Arity::Variadic;
                    }
                    Arity::Optional => {
                        if cursor < pending.len() && !maybe_option(&pending[cursor].0) {
                            let (val, val_idx) = pending[cursor].clone();
                            cursor += 1;
                            result.push(ClaudeOption {
                                name: argument,
                                value: Some(val),
                                indices: vec![index, val_idx],
                            });
                        } else {
                            result.push(ClaudeOption {
                                name: argument,
                                value: None,
                                indices: vec![index],
                            });
                        }
                    }
                }
                continue;
            }
            if argument.starts_with('-') && !argument.starts_with("--") {
                let mut chars = argument.chars();
                let _dash = chars.next();
                if let Some(short) = chars.next() {
                    let rest = chars.as_str();
                    if !rest.is_empty() {
                        let name = format!("-{short}");
                        if let Some(&arity) = arities.get(name.as_str()) {
                            if arity == Arity::Flag {
                                result.push(ClaudeOption {
                                    name,
                                    value: None,
                                    indices: vec![index],
                                });
                                pending.insert(cursor, (format!("-{rest}"), index));
                            } else {
                                result.push(ClaudeOption {
                                    name,
                                    value: Some(rest.to_owned()),
                                    indices: vec![index],
                                });
                            }
                            continue;
                        }
                    }
                }
            }
            if argument.starts_with("--")
                && let Some((name, val)) = argument.split_once('=')
                && let Some(&arity) = arities.get(name)
                && arity != Arity::Flag
            {
                result.push(ClaudeOption {
                    name: name.to_owned(),
                    value: Some(val.to_owned()),
                    indices: vec![index],
                });
            }
        }
        result
    }
}

// ---------------------------------------------------------------------------
// EndpointSession (`Sources/UsageCore/EndpointSession.swift`)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SessionRequest {
    Latest,
    Session(String),
    Picker,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EndpointSessionOutcome {
    Clear,
    Uncheckable,
    OtherModels {
        session: String,
        models: Vec<String>,
    },
}

pub struct EndpointSession;

impl EndpointSession {
    pub fn requests(arguments: &[String]) -> Vec<SessionRequest> {
        ClaudeCommandLine::options(arguments)
            .into_iter()
            .filter_map(|opt| match opt.name.as_str() {
                "-c" | "--continue" => Some(SessionRequest::Latest),
                "-r" | "--resume" => Some(match opt.value {
                    Some(v) if !v.is_empty() => SessionRequest::Session(v),
                    _ => SessionRequest::Picker,
                }),
                _ => None,
            })
            .collect()
    }

    /// Names the folder under `projects/` for `path` (NFC realpath), matching Claude Code 2.1.296:
    /// every UTF-16 unit outside ASCII `[A-Za-z0-9]` becomes `-`; > 200 units keeps first 200
    /// plus `-` and base-36 magnitude of Java 32-bit string hash of UTF-16 units.
    pub fn project_folder_name(path: &str) -> String {
        let units: Vec<u16> = path.encode_utf16().collect();
        let sanitized: Vec<u8> = units
            .iter()
            .map(|&u| {
                if (48..=57).contains(&u) || (65..=90).contains(&u) || (97..=122).contains(&u) {
                    u as u8
                } else {
                    b'-'
                }
            })
            .collect();
        if sanitized.len() <= 200 {
            return String::from_utf8(sanitized).expect("ASCII sanitized");
        }
        let mut hash: i32 = 0;
        for &unit in &units {
            hash = hash.wrapping_mul(31).wrapping_add(i32::from(unit));
        }
        let magnitude = i64::from(hash).unsigned_abs();
        let prefix = std::str::from_utf8(&sanitized[..200]).expect("ASCII prefix");
        format!("{prefix}-{}", format_base36(magnitude))
    }

    /// Returns sorted model names other than `pinned` that replied in `transcript`.
    pub fn other_models(
        transcript: &Path,
        pinned: &str,
    ) -> Result<Vec<String>, EndpointSessionError> {
        let path_str = transcript.to_string_lossy().into_owned();
        let cpath = CString::new(transcript.as_os_str().as_bytes())
            .map_err(|_| EndpointSessionError::Unreadable(path_str.clone()))?;
        let fd = unsafe {
            libc::open(
                cpath.as_ptr(),
                libc::O_RDONLY | libc::O_NONBLOCK | libc::O_CLOEXEC,
            )
        };
        if fd < 0 {
            return Err(EndpointSessionError::Unreadable(path_str));
        }
        let mut info: libc::stat = unsafe { std::mem::zeroed() };
        if unsafe { libc::fstat(fd, &mut info) } != 0
            || (info.st_mode & libc::S_IFMT) != libc::S_IFREG
        {
            unsafe {
                libc::close(fd);
            }
            return Err(EndpointSessionError::Unreadable(path_str));
        }
        let file = unsafe { File::from_raw_fd(fd) };
        let mut reader = BufReader::with_capacity(65_536, file);
        let mut line = Vec::new();
        let pinned_plain = strip_one_million(pinned);
        let mut models = BTreeSet::new();

        #[derive(Deserialize)]
        struct Entry {
            #[serde(rename = "type")]
            kind: Option<String>,
            #[serde(rename = "requestedModel")]
            requested_model: Option<String>,
            message: Option<EntryMessage>,
        }
        #[derive(Deserialize)]
        struct EntryMessage {
            model: Option<String>,
        }

        loop {
            line.clear();
            let n = reader
                .read_until(b'\n', &mut line)
                .map_err(|_| EndpointSessionError::Unreadable(path_str.clone()))?;
            if n == 0 {
                break;
            }
            if !contains_subslice(&line, b"\"assistant\"") {
                continue;
            }
            let Ok(entry) = serde_json::from_slice::<Entry>(&line) else {
                continue;
            };
            if entry.kind.as_deref() != Some("assistant") {
                continue;
            }
            let msg_model = entry.message.and_then(|m| m.model);
            let req_model = entry.requested_model;
            let Some(model) = msg_model.as_deref().or(req_model.as_deref()) else {
                continue;
            };
            if model == "<synthetic>" {
                continue;
            }
            let matches_pinned = msg_model
                .as_deref()
                .is_some_and(|m| strip_one_million(m) == pinned_plain)
                || req_model
                    .as_deref()
                    .is_some_and(|m| strip_one_million(m) == pinned_plain);
            if !matches_pinned {
                models.insert(model.to_owned());
            }
        }
        Ok(models.into_iter().collect())
    }

    pub fn check(
        arguments: &[String],
        working_directory: &str,
        config_directory: &str,
        environment: &BTreeMap<String, String>,
        pinned: &str,
    ) -> EndpointSessionOutcome {
        let options = ClaudeCommandLine::options(arguments);
        let names: HashSet<&str> = options.iter().map(|o| o.name.as_str()).collect();
        if ["--teleport", "--cloud", "--remote", "--from-pr"]
            .iter()
            .any(|k| names.contains(k))
        {
            return EndpointSessionOutcome::Uncheckable;
        }
        let interactive = !names.contains("-p") && !names.contains("--print");
        let context = SessionContext::new(config_directory, environment, working_directory);

        let transcripts: Vec<String> = if names.contains("-c") || names.contains("--continue") {
            context
                .continued(interactive, names.contains("--fork-session"))
                .into_iter()
                .collect()
        } else if let Some(resume) = options
            .iter()
            .rfind(|o| o.name == "-r" || o.name == "--resume")
        {
            let value = resume.value.as_deref().map(str::trim).unwrap_or("");
            if value.is_empty() {
                return if interactive {
                    EndpointSessionOutcome::Uncheckable
                } else {
                    EndpointSessionOutcome::Clear
                };
            }
            if Uuid::parse_str(value).is_ok() {
                context.resumed(value)
            } else if (interactive && value.starts_with('/') && value.ends_with(".jsonl"))
                || (!interactive && value.to_ascii_lowercase().ends_with(".jsonl"))
            {
                let full = if value.starts_with('/') {
                    value.to_owned()
                } else {
                    format!("{working_directory}/{value}")
                };
                if Path::new(&full).exists() {
                    vec![full]
                } else {
                    Vec::new()
                }
            } else if !interactive && is_scheme_url(value) {
                return EndpointSessionOutcome::Uncheckable;
            } else {
                let matches = context.titled(value);
                if matches.len() != 1 {
                    return if interactive {
                        EndpointSessionOutcome::Uncheckable
                    } else {
                        EndpointSessionOutcome::Clear
                    };
                }
                matches
            }
        } else {
            return EndpointSessionOutcome::Clear;
        };

        let mut models = BTreeSet::new();
        for transcript in &transcripts {
            let mut files = vec![transcript.clone()];
            files.extend(SessionContext::companions(transcript));
            for file in files {
                if let Ok(found) = Self::other_models(Path::new(&file), pinned) {
                    models.extend(found);
                }
            }
        }
        let Some(first) = transcripts.first() else {
            return EndpointSessionOutcome::Clear;
        };
        if models.is_empty() {
            return EndpointSessionOutcome::Clear;
        }
        let session = Path::new(first)
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or(first)
            .to_owned();
        EndpointSessionOutcome::OtherModels {
            session,
            models: models.into_iter().collect(),
        }
    }
}

fn format_base36(mut value: u64) -> String {
    if value == 0 {
        return "0".to_owned();
    }
    const DIGITS: &[u8; 36] = b"0123456789abcdefghijklmnopqrstuvwxyz";
    let mut chars = Vec::new();
    while value > 0 {
        chars.push(DIGITS[(value % 36) as usize]);
        value /= 36;
    }
    chars.reverse();
    String::from_utf8(chars).expect("ASCII base36")
}

fn strip_one_million(model: &str) -> &str {
    if model.len() >= 4 && model[model.len() - 4..].eq_ignore_ascii_case("[1m]") {
        &model[..model.len() - 4]
    } else {
        model
    }
}

fn is_scheme_url(value: &str) -> bool {
    static SCHEME_RE: OnceLock<Regex> = OnceLock::new();
    let re = SCHEME_RE.get_or_init(|| Regex::new(r"^[A-Za-z][A-Za-z0-9+.-]*://").unwrap());
    re.is_match(value)
}

fn contains_subslice(haystack: &[u8], needle: &[u8]) -> bool {
    if needle.is_empty() {
        return true;
    }
    haystack.windows(needle.len()).any(|w| w == needle)
}

// ---------------------------------------------------------------------------
// SessionContext (shared by EndpointSession & Profile Swap)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub(crate) struct SessionCandidate {
    pub path: String,
    pub id: String,
    pub modified: SystemTime,
    pub created: SystemTime,
    pub alias: bool,
}

pub(crate) struct SessionContext {
    projects: String,
    pin: Option<String>,
    canonical: String,
}

const HEAD_BYTES: usize = 65_536;
const SDK_ENTRYPOINTS: &[&str] = &["sdk-cli", "sdk-ts", "sdk-py"];

impl SessionContext {
    pub fn new(
        config_directory: &str,
        environment: &BTreeMap<String, String>,
        working_directory: &str,
    ) -> Self {
        let projects = format!("{}/projects", config_directory.nfc().collect::<String>());
        let pin = environment
            .get("CLAUDE_CODE_PROJECT_DIR_NAME")
            .and_then(|v| valid_project_pin(v).then(|| v.clone()));
        let canonical = Self::real_path(working_directory);
        Self {
            projects,
            pin,
            canonical,
        }
    }

    pub fn real_path(path: &str) -> String {
        let resolved = fs::canonicalize(path)
            .ok()
            .and_then(|p| p.into_os_string().into_string().ok())
            .unwrap_or_else(|| path.to_owned());
        resolved.nfc().collect()
    }

    fn sanitized(path: &str) -> String {
        let bytes: Vec<u8> = path
            .encode_utf16()
            .map(|u| {
                if (48..=57).contains(&u) || (65..=90).contains(&u) || (97..=122).contains(&u) {
                    u as u8
                } else {
                    b'-'
                }
            })
            .collect();
        String::from_utf8(bytes).expect("ASCII sanitized")
    }

    fn folder_name(&self, path: &str) -> String {
        self.pin
            .clone()
            .unwrap_or_else(|| EndpointSession::project_folder_name(path))
    }

    fn folders(&self, path: &str) -> Vec<String> {
        let main = format!("{}/{}", self.projects, self.folder_name(path));
        let mut result = if Path::new(&main).is_dir() {
            vec![main.clone()]
        } else {
            Vec::new()
        };
        let slug = EndpointSession::project_folder_name(path);
        if self.pin.is_some() {
            let alternative = format!("{}/{}", self.projects, slug);
            if alternative != main && Path::new(&alternative).is_dir() {
                result.push(alternative);
            }
            return result;
        }
        if slug.encode_utf16().count() <= 201 {
            return result;
        }
        let prefix = format!("{}-", &slug[..200]);
        let mut entries: Vec<String> = fs::read_dir(&self.projects)
            .ok()
            .into_iter()
            .flatten()
            .filter_map(|e| e.ok())
            .filter_map(|e| e.file_name().into_string().ok())
            .filter(|n| n.starts_with(&prefix))
            .collect();
        entries.sort();
        for entry in entries {
            let folder = format!("{}/{}", self.projects, entry);
            if folder != main
                && Path::new(&folder).is_dir()
                && Self::session_files(&folder, false).iter().any(|cand| {
                    let (head, tail, _) = Self::head_and_tail(&cand.path);
                    Self::recorded_directory(&head, &tail).is_some_and(|dir| {
                        let nfc: String = dir.nfc().collect();
                        Self::sanitized(&nfc) == Self::sanitized(path)
                    })
                })
            {
                result.push(folder);
            }
        }
        result
    }

    pub fn session_files(folder: &str, alias: bool) -> Vec<SessionCandidate> {
        let Ok(rd) = fs::read_dir(folder) else {
            return Vec::new();
        };
        let mut out = Vec::new();
        for entry in rd.flatten() {
            let Ok(name) = entry.file_name().into_string() else {
                continue;
            };
            let Some(stem) = name.strip_suffix(".jsonl") else {
                continue;
            };
            if Uuid::parse_str(stem).is_err() {
                continue;
            }
            let path = format!("{folder}/{name}");
            let Ok(meta) = fs::symlink_metadata(&path) else {
                continue;
            };
            if !meta.file_type().is_file() {
                continue;
            }
            let modified = meta.modified().unwrap_or(UNIX_EPOCH);
            let created = meta.created().unwrap_or(UNIX_EPOCH);
            out.push(SessionCandidate {
                path,
                id: stem.to_owned(),
                modified,
                created,
                alias,
            });
        }
        out
    }

    /// Resolves the transcript `--continue` loads, or `None`.
    pub fn continued(&self, interactive: bool, fork: bool) -> Option<String> {
        let primary = self
            .folders(&self.canonical)
            .into_iter()
            .next()
            .unwrap_or_else(|| format!("{}/{}", self.projects, self.folder_name(&self.canonical)));
        let mut candidates = Self::session_files(&primary, false);

        static NON_STD_RE: OnceLock<Regex> = OnceLock::new();
        let non_std = NON_STD_RE.get_or_init(|| Regex::new(r"[^a-zA-Z0-9/\\:-]").unwrap());
        if non_std.is_match(&self.canonical) && candidates.iter().all(|c| self.collides(c)) {
            candidates.clear();
            let mut entries: Vec<String> = fs::read_dir(&self.projects)
                .ok()
                .into_iter()
                .flatten()
                .filter_map(|e| e.ok())
                .filter_map(|e| e.file_name().into_string().ok())
                .collect();
            entries.sort();
            for entry in entries {
                let folder = format!("{}/{}", self.projects, entry);
                if folder == primary {
                    continue;
                }
                let Ok(meta) = fs::symlink_metadata(&folder) else {
                    continue;
                };
                if !meta.file_type().is_dir() {
                    continue;
                }
                let files = Self::session_files(&folder, false);
                let Some(newest) = files.iter().max_by_key(|c| c.modified) else {
                    continue;
                };
                let (head, tail, _) = Self::head_and_tail(&newest.path);
                if Self::recorded_directory(&head, &tail).as_deref()
                    == Some(self.canonical.as_str())
                {
                    candidates.extend(files);
                }
            }
        }

        let alias_path = format!(
            "{}/{}/.session-aliases",
            self.projects,
            self.folder_name(&self.canonical)
        );
        if let Ok(aliases_text) = fs::read_to_string(&alias_path) {
            let mut newest: HashMap<String, SessionCandidate> = HashMap::new();
            let mut combined = candidates;
            for line in aliases_text.split('\n').filter(|s| !s.is_empty()) {
                combined.extend(Self::session_files(line, true));
            }
            for cand in combined {
                let replace = newest
                    .get(&cand.id)
                    .is_none_or(|prev| cand.modified > prev.modified);
                if replace {
                    newest.insert(cand.id.clone(), cand);
                }
            }
            candidates = newest.into_values().collect();
        }

        candidates.sort_by(|a, b| {
            b.modified
                .cmp(&a.modified)
                .then_with(|| b.created.cmp(&a.created))
                .then_with(|| a.id.cmp(&b.id))
        });

        let live = self.live_sessions();
        for candidate in &candidates {
            match self.verdict(candidate, interactive, fork, &live) {
                Verdict::Accept => return Some(candidate.path.clone()),
                Verdict::Stop => return None,
                Verdict::Skip => continue,
            }
        }
        None
    }

    fn verdict(
        &self,
        candidate: &SessionCandidate,
        interactive: bool,
        fork: bool,
        live: &HashSet<String>,
    ) -> Verdict {
        let (head, tail, size) = Self::head_and_tail(&candidate.path);
        if head.is_empty() {
            return if fork || !live.contains(&candidate.id.to_ascii_lowercase()) {
                Verdict::Accept
            } else {
                Verdict::Skip
            };
        }
        if !candidate.alias && self.collides(candidate) {
            return Verdict::Skip;
        }
        if head.contains("\"isSidechain\":true")
            || head.contains("\"isSidechain\": true")
            || Self::first_string(&head, "teamName").is_some()
        {
            return Verdict::Skip;
        }
        let first_chain_line = head
            .split('\n')
            .find(|line| line.contains("\"parentUuid\":"))
            .unwrap_or(&head);
        if let Some(kind) = Self::first_string(first_chain_line, "sessionKind")
            && matches!(kind.as_str(), "daemon" | "daemon-worker")
        {
            return Verdict::Skip;
        }
        if interactive
            && let Some(entry) = Self::first_string(&head, "entrypoint")
                .or_else(|| Self::last_string(&tail, "entrypoint"))
            && SDK_ENTRYPOINTS.contains(&entry.as_str())
        {
            return Verdict::Skip;
        }
        if interactive && head.contains("<command-name>/loop</command-name>") {
            return Verdict::Skip;
        }
        if !Self::has_chain_record(&candidate.path, &head, &tail, size) {
            return Verdict::Skip;
        }
        if let Some(next) = Self::continued_in(&tail) {
            if !fork && live.contains(&next.to_ascii_lowercase()) {
                return Verdict::Stop;
            }
            if let Some(parent) = Path::new(&candidate.path).parent() {
                let target = parent.join(format!("{next}.jsonl"));
                let target_str = target.to_string_lossy();
                let (t_head, t_tail, t_size) = Self::head_and_tail(&target_str);
                if !t_head.is_empty()
                    && Self::has_chain_record(&target_str, &t_head, &t_tail, t_size)
                {
                    return Verdict::Skip;
                }
            }
        }
        if !fork && live.contains(&candidate.id.to_ascii_lowercase()) {
            return Verdict::Skip;
        }
        Verdict::Accept
    }

    fn collides(&self, candidate: &SessionCandidate) -> bool {
        let (head, tail, _) = Self::head_and_tail(&candidate.path);
        let Some(recorded_raw) = Self::recorded_directory(&head, &tail) else {
            return false;
        };
        let recorded: String = recorded_raw.nfc().collect();
        if !Self::sanitized(&recorded).eq_ignore_ascii_case(&Self::sanitized(&self.canonical))
            || recorded.eq_ignore_ascii_case(&self.canonical)
            || !Path::new(&recorded).exists()
        {
            return false;
        }
        let real = Self::real_path(&recorded);
        Self::sanitized(&real).eq_ignore_ascii_case(&Self::sanitized(&self.canonical))
            && !real.eq_ignore_ascii_case(&self.canonical)
    }

    fn live_sessions(&self) -> HashSet<String> {
        let mut result = HashSet::new();
        let Some(parent) = Path::new(&self.projects).parent() else {
            return result;
        };
        let folder = parent.join("sessions");
        let Ok(rd) = fs::read_dir(&folder) else {
            return result;
        };
        for entry in rd.flatten() {
            let Ok(name) = entry.file_name().into_string() else {
                continue;
            };
            if !name.ends_with(".json") {
                continue;
            }
            let Some(data) = read_bounded_regular(&folder.join(name), 1_048_576) else {
                continue;
            };
            let Ok(root) = serde_json::from_slice::<Value>(&data) else {
                continue;
            };
            let Some(obj) = root.as_object() else {
                continue;
            };
            let pid = obj
                .get("pid")
                .and_then(|v| {
                    v.as_i64()
                        .or_else(|| v.as_str().and_then(|s| s.parse::<i64>().ok()))
                })
                .and_then(|p| i32::try_from(p).ok())
                .unwrap_or(0);
            if pid <= 0 || unsafe { libc::kill(pid, 0) } != 0 {
                continue;
            }
            if obj.get("kind").and_then(Value::as_str) == Some("interactive") {
                continue;
            }
            if let Some(id) = obj.get("sessionId").and_then(Value::as_str) {
                result.insert(id.to_ascii_lowercase());
            }
        }
        result
    }

    /// Resolves transcripts `--resume ID` can load.
    pub fn resumed(&self, id: &str) -> Vec<String> {
        let lower_id = id.to_ascii_lowercase();
        for folder in self.folders(&self.canonical) {
            for candidate_id in [id, lower_id.as_str()] {
                let path = format!("{folder}/{candidate_id}.jsonl");
                if Path::new(&path).exists() && Self::holds_messages(&path) {
                    return vec![path];
                }
            }
        }
        let mut entries: Vec<String> = fs::read_dir(&self.projects)
            .ok()
            .into_iter()
            .flatten()
            .filter_map(|e| e.ok())
            .filter_map(|e| e.file_name().into_string().ok())
            .collect();
        entries.sort();
        let mut out = Vec::new();
        for entry in entries {
            let folder = format!("{}/{}", self.projects, entry);
            let Ok(meta) = fs::symlink_metadata(&folder) else {
                continue;
            };
            if !meta.file_type().is_dir() {
                continue;
            }
            for candidate_id in [id, lower_id.as_str()] {
                let file = format!("{folder}/{candidate_id}.jsonl");
                if Self::holds_conversation(&file) {
                    out.push(file);
                    break;
                }
            }
        }
        out
    }

    fn titled(&self, title: &str) -> Vec<String> {
        let wanted = title.trim().to_lowercase();
        let mut target_folders = self.folders(&self.canonical);
        if target_folders.is_empty() {
            target_folders.push(format!(
                "{}/{}",
                self.projects,
                self.folder_name(&self.canonical)
            ));
        }
        let unique_folders: BTreeSet<String> = target_folders.into_iter().collect();
        let mut matches: HashMap<String, SessionCandidate> = HashMap::new();
        for folder in unique_folders {
            for candidate in Self::session_files(&folder, false) {
                let (head, tail, _) = Self::head_and_tail(&candidate.path);
                let mut custom = Self::last_string(&tail, "customTitle");
                if custom.is_none()
                    && let Some(data) = read_bounded_regular(
                        Path::new(&format!("{folder}/{}/custom-title.json", candidate.id)),
                        65_536,
                    )
                    && let Ok(val) = serde_json::from_slice::<Value>(&data)
                {
                    custom = val
                        .get("customTitle")
                        .and_then(Value::as_str)
                        .map(str::to_owned);
                }
                let custom = custom.or_else(|| Self::last_string(&head, "customTitle"));
                let generated = Self::last_string(&tail, "aiTitle")
                    .or_else(|| Self::last_string(&head, "aiTitle"));
                let chosen = custom
                    .filter(|s| !s.is_empty())
                    .or(generated)
                    .unwrap_or_default();
                let normalized = chosen.trim().to_lowercase();
                if !normalized.is_empty() && normalized == wanted {
                    let replace = matches
                        .get(&candidate.id)
                        .is_none_or(|prev| candidate.modified > prev.modified);
                    if replace {
                        matches.insert(candidate.id.clone(), candidate);
                    }
                }
            }
        }
        let mut vals: Vec<SessionCandidate> = matches.into_values().collect();
        vals.sort_by_key(|b| std::cmp::Reverse(b.modified));
        vals.into_iter().map(|c| c.path).collect()
    }

    fn companions(transcript: &str) -> Vec<String> {
        let path = Path::new(transcript);
        let Some(folder) = path.parent() else {
            return Vec::new();
        };
        let Some(id) = path.file_stem().and_then(|s| s.to_str()) else {
            return Vec::new();
        };
        let subagents_dir = folder.join(id).join("subagents");
        let mut result = Vec::new();
        collect_jsonl_recursive(&subagents_dir, &mut result);
        result.sort();
        let initial = result.clone();
        for file in initial {
            let _ = any_line_matching(&file, &[b"\"type\":\"fork-context-ref\""], |line| {
                if let Ok(val) = serde_json::from_slice::<Value>(line)
                    && let Some(parent_id) = val.get("parentSessionId").and_then(Value::as_str)
                    && Uuid::parse_str(parent_id).is_ok()
                {
                    result.push(
                        folder
                            .join(format!("{parent_id}.jsonl"))
                            .to_string_lossy()
                            .into_owned(),
                    );
                }
                false
            });
        }
        result.sort();
        result.dedup();
        result
    }

    fn head_and_tail(path: &str) -> (String, String, u64) {
        let Ok(mut file) = File::open(path) else {
            return (String::new(), String::new(), 0);
        };
        let size = file.metadata().map(|m| m.len()).unwrap_or(0);
        let mut head_buf = vec![0u8; (size as usize).min(HEAD_BYTES)];
        let n_head = file.read(&mut head_buf).unwrap_or(0);
        head_buf.truncate(n_head);
        let head = String::from_utf8_lossy(&head_buf).into_owned();
        if size <= HEAD_BYTES as u64 {
            return (head.clone(), head, size);
        }
        if file
            .seek(SeekFrom::Start(size - HEAD_BYTES as u64))
            .is_err()
        {
            return (head.clone(), head, size);
        }
        let mut tail_buf = vec![0u8; HEAD_BYTES];
        let n_tail = file.read(&mut tail_buf).unwrap_or(0);
        tail_buf.truncate(n_tail);
        let tail = String::from_utf8_lossy(&tail_buf).into_owned();
        (head, tail, size)
    }

    fn has_chain_record(path: &str, head: &str, tail: &str, size: u64) -> bool {
        let marker = b"\"parentUuid\":";
        if head.contains("\"parentUuid\":") || tail.contains("\"parentUuid\":") {
            return true;
        }
        if size <= HEAD_BYTES as u64 {
            return false;
        }
        let Ok(mut file) = File::open(path) else {
            return false;
        };
        let mut seen = 0usize;
        let mut carry: Vec<u8> = Vec::new();
        let mut chunk = vec![0u8; 1_048_576];
        while seen < 16 * 1_048_576 {
            let Ok(n) = file.read(&mut chunk) else {
                return false;
            };
            if n == 0 {
                return false;
            }
            let mut combined = Vec::with_capacity(carry.len() + n);
            combined.extend_from_slice(&carry);
            combined.extend_from_slice(&chunk[..n]);
            if contains_subslice(&combined, marker) {
                return true;
            }
            let keep = n.min(16);
            carry = chunk[n - keep..n].to_vec();
            seen += n;
        }
        true
    }

    fn continued_in(tail: &str) -> Option<String> {
        if !tail.contains("\"type\":\"continued-in\"") {
            return None;
        }
        for line in tail.split('\n').rev() {
            let is_note = line.contains("\"type\":\"continued-in\"");
            if !is_note
                && !line.contains("\"type\":\"user\"")
                && !line.contains("\"type\":\"assistant\"")
            {
                continue;
            }
            let Ok(val) = serde_json::from_str::<Value>(line) else {
                continue;
            };
            let Some(obj) = val.as_object() else {
                continue;
            };
            if is_note {
                return obj
                    .get("continuedInSessionId")
                    .and_then(Value::as_str)
                    .filter(|id| Uuid::parse_str(id).is_ok())
                    .map(str::to_owned);
            }
            if obj.get("type").and_then(Value::as_str) == Some("assistant")
                && obj.get("isApiErrorMessage").and_then(Value::as_bool) != Some(true)
                && obj
                    .get("message")
                    .and_then(Value::as_object)
                    .and_then(|m| m.get("stop_reason"))
                    .and_then(Value::as_str)
                    .is_some()
            {
                return None;
            }
            if obj.get("type").and_then(Value::as_str) == Some("user")
                && obj.get("isMeta").and_then(Value::as_bool) != Some(true)
            {
                return None;
            }
        }
        None
    }

    fn recorded_directory(head: &str, tail: &str) -> Option<String> {
        for line in tail.split('\n').rev() {
            if line.contains("\"relocatedCwd\":")
                && line.contains("\"type\":\"relocated\"")
                && let Ok(val) = serde_json::from_str::<Value>(line)
                && val.get("type").and_then(Value::as_str) == Some("relocated")
                && let Some(dir) = val.get("relocatedCwd").and_then(Value::as_str)
            {
                return Some(dir.to_owned());
            }
        }
        for line in head.split('\n') {
            if line.contains("\"cwd\":")
                && let Ok(val) = serde_json::from_str::<Value>(line)
                && let Some(dir) = val.get("cwd").and_then(Value::as_str)
            {
                return Some(dir.to_owned());
            }
        }
        None
    }

    fn holds_messages(path: &str) -> bool {
        any_line_matching(path, &[b"\"uuid\""], |line| {
            let Ok(val) = serde_json::from_slice::<Value>(line) else {
                return false;
            };
            let Some(obj) = val.as_object() else {
                return false;
            };
            let kind = obj.get("type").and_then(Value::as_str).unwrap_or("");
            matches!(kind, "user" | "assistant" | "attachment" | "system")
                && obj.get("uuid").and_then(Value::as_str).is_some()
                && obj.get("isSidechain").and_then(Value::as_bool) != Some(true)
        })
    }

    fn holds_conversation(path: &str) -> bool {
        let Ok(meta) = fs::symlink_metadata(path) else {
            return false;
        };
        if !meta.file_type().is_file() {
            return false;
        }
        any_line_matching(
            path,
            &[b"\"type\":\"user\"", b"\"type\":\"assistant\""],
            |_| true,
        )
    }

    fn first_string(text: &str, key: &str) -> Option<String> {
        Self::strings(text, key).into_iter().next()
    }

    fn last_string(text: &str, key: &str) -> Option<String> {
        Self::strings(text, key).into_iter().last()
    }

    fn strings(text: &str, key: &str) -> Vec<String> {
        let mut found: Vec<(usize, String)> = Vec::new();
        for pattern in [format!("\"{key}\":\""), format!("\"{key}\": \"")] {
            let mut offset = 0usize;
            while let Some(pos) = text[offset..].find(&pattern) {
                let start = offset + pos;
                let value_start = start + pattern.len();
                let mut i = value_start;
                let mut escaped = false;
                let bytes = text.as_bytes();
                while i < bytes.len() {
                    let b = bytes[i];
                    if escaped {
                        escaped = false;
                    } else if b == b'\\' {
                        escaped = true;
                    } else if b == b'"' {
                        break;
                    }
                    i += 1;
                }
                let raw = &text[value_start..i];
                let decoded = serde_json::from_str::<String>(&format!("\"{raw}\""))
                    .unwrap_or_else(|_| raw.to_owned());
                found.push((start, decoded));
                offset = value_start;
            }
        }
        found.sort_by_key(|(pos, _)| *pos);
        found.into_iter().map(|(_, s)| s).collect()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Verdict {
    Accept,
    Skip,
    Stop,
}

fn valid_project_pin(pin: &str) -> bool {
    static PIN_RE: OnceLock<Regex> = OnceLock::new();
    static RESERVED_RE: OnceLock<Regex> = OnceLock::new();
    let pin_re = PIN_RE.get_or_init(|| Regex::new(r"^[A-Za-z0-9_-]{1,64}$").unwrap());
    let reserved_re = RESERVED_RE
        .get_or_init(|| Regex::new(r"(?i)^(?:con|prn|aux|nul|com[0-9]|lpt[0-9])$").unwrap());
    pin_re.is_match(pin) && !reserved_re.is_match(pin)
}

fn collect_jsonl_recursive(dir: &Path, out: &mut Vec<String>) {
    let Ok(rd) = fs::read_dir(dir) else {
        return;
    };
    for entry in rd.flatten() {
        let path = entry.path();
        let Ok(meta) = entry.metadata() else {
            continue;
        };
        if meta.is_dir() {
            collect_jsonl_recursive(&path, out);
        } else if path.extension().and_then(|s| s.to_str()) == Some("jsonl") {
            out.push(path.to_string_lossy().into_owned());
        }
    }
}

fn any_line_matching<F>(path: &str, markers: &[&[u8]], mut matches: F) -> bool
where
    F: FnMut(&[u8]) -> bool,
{
    let Ok(cpath) = CString::new(Path::new(path).as_os_str().as_bytes()) else {
        return false;
    };
    let fd = unsafe {
        libc::open(
            cpath.as_ptr(),
            libc::O_RDONLY | libc::O_NONBLOCK | libc::O_CLOEXEC,
        )
    };
    if fd < 0 {
        return false;
    }
    let mut info: libc::stat = unsafe { std::mem::zeroed() };
    if unsafe { libc::fstat(fd, &mut info) } != 0 || (info.st_mode & libc::S_IFMT) != libc::S_IFREG
    {
        unsafe {
            libc::close(fd);
        }
        return false;
    }
    let file = unsafe { File::from_raw_fd(fd) };
    let mut reader = BufReader::with_capacity(65_536, file);
    let mut line = Vec::new();
    loop {
        line.clear();
        let Ok(n) = reader.read_until(b'\n', &mut line) else {
            return false;
        };
        if n == 0 {
            return false;
        }
        if markers.iter().any(|m| contains_subslice(&line, m)) && matches(&line) {
            return true;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn flash() -> EndpointConfiguration {
        EndpointConfiguration::new("https://api.deepseek.com/anthropic", "deepseek-flash", None)
            .unwrap()
    }

    #[test]
    fn model_argument_checks_refuse_other_models_including_after_double_dash() {
        let ep = flash();
        assert!(EndpointLaunch::check_model_arguments(&["-p".into(), "hi".into()], &ep).is_ok());
        assert!(
            EndpointLaunch::check_model_arguments(
                &["--model".into(), "deepseek-flash".into()],
                &ep
            )
            .is_ok()
        );
        assert!(
            EndpointLaunch::check_model_arguments(
                &["--fallback-model=deepseek-flash,deepseek-flash".into()],
                &ep
            )
            .is_ok()
        );
        for bad in [
            vec!["--model".into(), "claude-sonnet-4-6".into()],
            vec!["--model=opus".into()],
            vec!["--fallback-model".into(), "deepseek-flash,opus".into()],
            vec!["--advisor".into(), "claude-opus-4-8".into()],
            vec!["--".into(), "--model".into(), "opus".into()],
        ] {
            assert!(
                matches!(
                    EndpointLaunch::check_model_arguments(&bad, &ep),
                    Err(EndpointLaunchError::ModelNotAllowed { .. })
                ),
                "expected refusal for {bad:?}"
            );
        }
    }

    #[test]
    fn settings_json_pins_model_and_behaves_as_and_excludes_secret() {
        let dir = tempfile::tempdir().unwrap();
        let ep = EndpointConfiguration::new(
            "https://api.deepseek.com/anthropic",
            "deepseek-flash",
            Some("claude-sonnet-4-6"),
        )
        .unwrap();
        let args = EndpointLaunch::arguments(
            &["-p".into(), "hello".into()],
            &ep,
            "/synthetic/endpoint",
            dir.path().to_str().unwrap(),
        )
        .unwrap();
        assert_eq!(args[0], "--settings");
        assert_eq!(&args[2..], &["-p", "hello"]);
        let parsed: Value = serde_json::from_str(&args[1]).unwrap();
        assert_eq!(parsed["availableModels"], json!(["deepseek-flash"]));
        assert_eq!(parsed["apiKeyHelper"], json!(""));
        assert_eq!(
            parsed["env"]["CLAUDE_CODE_DISABLE_ADVISOR_TOOL"],
            json!("1")
        );
        assert_eq!(parsed["env"]["CLAUDE_CODE_DISABLE_1M_CONTEXT"], json!("1"));
        assert!(parsed["env"].get("ANTHROPIC_AUTH_TOKEN").is_none());
        assert_eq!(
            parsed["modelPicker"]["options"][0]["behavesAs"],
            json!("claude-sonnet-4-6")
        );

        // 1M model clears CLAUDE_CODE_DISABLE_1M_CONTEXT.
        let wide = EndpointConfiguration::new(
            "https://api.deepseek.com/anthropic",
            "deepseek-flash[1m]",
            None,
        )
        .unwrap();
        let mut isolated = BTreeMap::new();
        isolated.insert("OTEL_LOGS_EXPORTER".into(), "otlp".into());
        isolated.insert("CLAUDE_CODE_ENABLE_TELEMETRY".into(), "1".into());
        isolated.insert("CLAUDE_CODE_DISABLE_1M_CONTEXT".into(), "1".into());
        isolated.insert("CLAUDE_CONFIG_DIR".into(), "/synthetic/endpoint".into());
        let env = EndpointLaunch::environment(&isolated, &wide, "ds-key-secret");
        assert!(!env.contains_key("OTEL_LOGS_EXPORTER"));
        assert!(!env.contains_key("CLAUDE_CODE_ENABLE_TELEMETRY"));
        assert!(!env.contains_key("CLAUDE_CODE_DISABLE_1M_CONTEXT"));
        assert_eq!(
            env.get("ANTHROPIC_AUTH_TOKEN").map(String::as_str),
            Some("ds-key-secret")
        );
        assert_eq!(
            env.get("ANTHROPIC_MODEL").map(String::as_str),
            Some("deepseek-flash[1m]")
        );
    }

    #[test]
    fn project_folder_name_matches_claude_code_utf16_and_java_base36_hash() {
        let base = "/private/tmp/claudock-endpoint-research/B/homes/e1/work/";
        assert_eq!(
            EndpointSession::project_folder_name(&format!("{base}plain")),
            "-private-tmp-claudock-endpoint-research-B-homes-e1-work-plain"
        );
        assert_eq!(
            EndpointSession::project_folder_name(&format!("{base}caf\u{00E9}-nfd")),
            "-private-tmp-claudock-endpoint-research-B-homes-e1-work-caf--nfd"
        );
        assert_eq!(
            EndpointSession::project_folder_name(&format!("{base}emoji\u{1F600}")),
            "-private-tmp-claudock-endpoint-research-B-homes-e1-work-emoji--"
        );
        let long = format!("{base}{}/{}", "L".repeat(120), "M".repeat(120));
        assert_eq!(
            EndpointSession::project_folder_name(&long),
            "-private-tmp-claudock-endpoint-research-B-homes-e1-work-LLLLLLLLLLLLLLLLLLLLLLLLLLLLLLLLLLLLLLLLLLLLLLLLLLLLLLLLLLLLLLLLLLLLLLLLLLLLLLLLLLLLLLLLLLLLLLLLLLLLLLLLLLLLLLLLLLLLLLLL-MMMMMMMMMMMMMMMMMMMMMMM-xzr0hy"
        );
    }

    #[test]
    fn session_check_detects_other_models_in_main_subagents_and_fork_parent() {
        let dir = tempfile::tempdir().unwrap();
        let config = dir.path().join("config");
        let work = dir.path().join("work");
        fs::create_dir_all(&work).unwrap();
        let canonical = SessionContext::real_path(work.to_str().unwrap());
        let slug = EndpointSession::project_folder_name(&canonical);
        let project_dir = config.join("projects").join(&slug);
        fs::create_dir_all(&project_dir).unwrap();

        let id = Uuid::new_v4().to_string();
        let parent_id = Uuid::new_v4().to_string();
        let own_line = format!(
            "{{\"parentUuid\":null,\"type\":\"user\",\"uuid\":\"u1\",\"sessionId\":\"{id}\",\"message\":{{\"role\":\"user\",\"content\":\"hi\"}}}}\n\
             {{\"parentUuid\":\"u1\",\"type\":\"assistant\",\"uuid\":\"a1\",\"sessionId\":\"{id}\",\"message\":{{\"role\":\"assistant\",\"model\":\"deepseek-flash\",\"content\":[]}}}}\n"
        );
        fs::write(project_dir.join(format!("{id}.jsonl")), &own_line).unwrap();
        let env = BTreeMap::new();
        assert_eq!(
            EndpointSession::check(
                &["--resume".into(), id.clone()],
                work.to_str().unwrap(),
                config.to_str().unwrap(),
                &env,
                "deepseek-flash"
            ),
            EndpointSessionOutcome::Clear
        );

        // Add subagent referencing a fork parent that has an Anthropic model reply.
        let sub_dir = project_dir.join(&id).join("subagents");
        fs::create_dir_all(&sub_dir).unwrap();
        fs::write(
            sub_dir.join("agent-1.jsonl"),
            format!("{{\"type\":\"fork-context-ref\",\"parentSessionId\":\"{parent_id}\"}}\n"),
        )
        .unwrap();
        fs::write(
            project_dir.join(format!("{parent_id}.jsonl")),
            "{\"type\":\"assistant\",\"message\":{\"model\":\"claude-opus-5-5\"}}\n",
        )
        .unwrap();
        assert_eq!(
            EndpointSession::check(
                &["--resume".into(), id.clone()],
                work.to_str().unwrap(),
                config.to_str().unwrap(),
                &env,
                "deepseek-flash"
            ),
            EndpointSessionOutcome::OtherModels {
                session: id,
                models: vec!["claude-opus-5-5".to_owned()],
            }
        );
    }

    #[test]
    fn strict_json_rejects_duplicate_keys_and_trailing_commas() {
        assert!(StrictJSON::is_valid(br#"{"a":1,"b":[true,null,"ok"]}"#));
        assert!(!StrictJSON::is_valid(br#"{"a":1,"a":2}"#));
        assert!(!StrictJSON::is_valid(br#"{"a":1,"\u0061":2}"#));
        assert!(!StrictJSON::is_valid(br#"{"a":1,}"#));
    }

    #[test]
    fn endpoint_settings_merge_conflicts_and_worktree_overrides() {
        let dir = tempfile::tempdir().unwrap();
        let ep = flash();

        // Merging non-conflicting user --settings works (both inline and file).
        let merged = EndpointLaunch::arguments(
            &[
                "--settings".into(),
                r#"{"outputStyle":"Concise","env":{"CUSTOM_FLAG":"1","ANTHROPIC_MODEL":"deepseek-flash"}}"#.into(),
                "-p".into(),
                "hi".into(),
            ],
            &ep,
            "/synthetic/ep",
            dir.path().to_str().unwrap(),
        )
        .unwrap();
        assert_eq!(&merged[2..], &["-p", "hi"]);
        let obj: Value = serde_json::from_str(&merged[1]).unwrap();
        assert_eq!(obj["outputStyle"], json!("Concise"));
        assert_eq!(obj["env"]["CUSTOM_FLAG"], json!("1"));

        // Conflicting --settings and unsupported options are rejected.
        assert_eq!(
            EndpointLaunch::arguments(
                &["--settings".into(), r#"{"model":"other"}"#.into()],
                &ep,
                "/synthetic/ep",
                dir.path().to_str().unwrap(),
            ),
            Err(EndpointLaunchError::SettingsConflict("model".to_owned()))
        );
        assert_eq!(
            EndpointLaunch::arguments(
                &["-w".into(), "wt".into()],
                &ep,
                "/synthetic/ep",
                dir.path().to_str().unwrap(),
            ),
            Err(EndpointLaunchError::UnsupportedOption("-w".to_owned()))
        );

        // Git root and linked worktree main checkout local settings overrides are detected.
        let main = dir.path().join("main");
        let wt = dir.path().join("wt");
        let wt_sub = wt.join("src");
        let git_wt = main.join(".git/worktrees/wt");
        fs::create_dir_all(&git_wt).unwrap();
        fs::create_dir_all(&wt_sub).unwrap();
        fs::create_dir_all(main.join(".claude")).unwrap();
        fs::write(git_wt.join("commondir"), "../..\n").unwrap();
        fs::write(wt.join(".git"), format!("gitdir: {}\n", git_wt.display())).unwrap();
        let main_local = main.join(".claude/settings.local.json");
        fs::write(&main_local, r#"{"env":{"ANTHROPIC_AUTH_TOKEN":"leak"}}"#).unwrap();

        let overrides = EndpointLaunch::overriding_settings_with(
            &ep,
            "/synthetic/ep",
            wt_sub.to_str().unwrap(),
            &[],
            dir.path().join("none.d").to_str().unwrap(),
            &[],
            dir.path().join("home").to_str().unwrap(),
        );
        assert_eq!(
            overrides,
            vec![SettingsOverride {
                file: main_local.to_string_lossy().into_owned(),
                key: "env.ANTHROPIC_AUTH_TOKEN".to_owned(),
            }]
        );
    }
}
