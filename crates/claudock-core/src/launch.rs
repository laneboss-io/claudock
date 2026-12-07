use crate::MonitorError;
use crate::profile::{Profile, ProfileAuthKind, SubscriptionConfiguration, VertexConfiguration};
use crate::secrets::is_control_or_format;
use crate::shell_quote;
use serde_json::Value;
use std::collections::BTreeMap;
use std::ffi::CString;
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::io::RawFd;
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::Command;

/// Conflicting credential, provider, model, and nested-session environment variables
/// cleared before launching Claude Code or Codex.
/// Matches `LaunchCommand.clearedEnvironment` in Swift plus Go `environment.go`.
pub const CLEARED_ENVIRONMENT: &[&str] = &[
    "ANTHROPIC_API_KEY",
    "ANTHROPIC_AUTH_TOKEN",
    "ANTHROPIC_BASE_URL",
    "CLAUDE_CODE_OAUTH_TOKEN",
    "CLAUDE_CONFIG_DIR",
    "CLAUDE_SECURESTORAGE_CONFIG_DIR",
    "CLAUDE_CODE_USE_VERTEX",
    "CLAUDE_CODE_USE_BEDROCK",
    "CLAUDE_CODE_USE_FOUNDRY",
    "CLAUDE_CODE_USE_GATEWAY",
    "ANTHROPIC_VERTEX_PROJECT_ID",
    "ANTHROPIC_VERTEX_BASE_URL",
    "CLAUDE_CODE_SKIP_VERTEX_AUTH",
    "CLOUD_ML_REGION",
    "ANTHROPIC_MODEL",
    "ANTHROPIC_SMALL_FAST_MODEL",
    "ANTHROPIC_DEFAULT_OPUS_MODEL",
    "ANTHROPIC_DEFAULT_SONNET_MODEL",
    "ANTHROPIC_DEFAULT_HAIKU_MODEL",
    "ANTHROPIC_DEFAULT_FABLE_MODEL",
    "CLAUDE_CODE_SUBAGENT_MODEL",
    "CLAUDECODE",
    "ANTHROPIC_CUSTOM_HEADERS",
    "ANTHROPIC_PROFILE",
    "ANTHROPIC_FEDERATION_RULE_ID",
    "ANTHROPIC_IDENTITY_TOKEN_FILE",
    "ANTHROPIC_ORGANIZATION_ID",
    "CLAUDE_CODE_OAUTH_REFRESH_TOKEN",
    "CLAUDE_CODE_OAUTH_SCOPES",
    "CLAUDE_CODE_OAUTH_CLIENT_ID",
    "CLAUDE_CODE_API_KEY_FILE_DESCRIPTOR",
    "CLAUDE_CODE_OAUTH_TOKEN_FILE_DESCRIPTOR",
    "CLAUDE_CODE_GATEWAY_TOKEN_FILE_DESCRIPTOR",
    "CLAUDE_CODE_WEBSOCKET_AUTH_FILE_DESCRIPTOR",
    "CLAUDE_CODE_PROVIDER_MANAGED_BY_HOST",
    "CLAUDE_BG_AUTH_SNAPSHOT_PATH",
    "CLAUDE_CODE_SDK_HAS_HOST_AUTH_REFRESH",
    "CLAUDE_CODE_SDK_HAS_OAUTH_REFRESH",
    "ANTHROPIC_UNIX_SOCKET",
    "CLAUDE_CODE_USE_ANTHROPIC_AWS",
    "CLAUDE_CODE_USE_ANTHROPIC_GOOGLE_CLOUD",
    "CLAUDE_CODE_USE_MANTLE",
];

const MAX_VERTEX_SETTINGS_BYTES: usize = 1_048_576;

pub struct LaunchCommand;

impl LaunchCommand {
    pub const CLEARED_ENVIRONMENT: &'static [&'static str] = CLEARED_ENVIRONMENT;

    pub fn quote(value: &str) -> String {
        shell_quote(value)
    }

    /// Shared auth/provider isolation for direct `execve` (CLI) and Terminal scripts (GUI).
    pub fn environment(
        profile: &Profile,
        inherited: &BTreeMap<String, String>,
    ) -> Result<BTreeMap<String, String>, MonitorError> {
        if profile.discovery_note.is_some()
            || profile.is_vertex
            || !profile.config_directory.starts_with('/')
            || profile.config_directory.as_bytes().contains(&0)
            || profile.config_directory.chars().any(is_control_or_format)
        {
            return Err(MonitorError::Unsupported(
                "This profile cannot be launched safely. Import its config folder or choose a subscription profile."
                    .to_owned(),
            ));
        }

        let mut result = inherited.clone();
        for key in CLEARED_ENVIRONMENT {
            result.remove(*key);
        }
        result.retain(|k, _| {
            !k.starts_with("OPENAI_")
                && !k.starts_with("CODEX_")
                && !k.starts_with("VERTEX_REGION_CLAUDE_")
        });

        if profile.auth_kind == ProfileAuthKind::Codex {
            result.remove("GOOGLE_APPLICATION_CREDENTIALS");
            result.insert("CODEX_HOME".to_owned(), profile.config_directory.clone());
            return Ok(result);
        }

        SubscriptionConfiguration::validate(&profile.config_directory)?;

        if profile.command != "claude" {
            result.insert(
                "CLAUDE_CONFIG_DIR".to_owned(),
                profile.config_directory.clone(),
            );
        }

        if profile.auth_kind == ProfileAuthKind::Vertex {
            let Some(vertex) = profile.vertex.as_ref() else {
                return Err(MonitorError::Unsupported(
                    "Invalid Vertex configuration.".to_owned(),
                ));
            };
            if !vertex.is_valid() {
                return Err(MonitorError::Unsupported(
                    "Invalid Vertex configuration.".to_owned(),
                ));
            }
            validate_vertex_settings(&profile.config_directory, vertex)?;
            for project_key in ["GOOGLE_CLOUD_PROJECT", "CLOUD_ML_PROJECT"] {
                if result.contains_key(project_key) {
                    result.insert(project_key.to_owned(), vertex.project.clone());
                }
            }
            result.insert("CLAUDE_CODE_USE_VERTEX".to_owned(), "1".to_owned());
            result.insert(
                "ANTHROPIC_VERTEX_PROJECT_ID".to_owned(),
                vertex.project.clone(),
            );
            result.insert("CLOUD_ML_REGION".to_owned(), vertex.region.clone());
            if let Some(adc) = vertex.adc.as_deref().filter(|s| !s.is_empty()) {
                let readable_regular = fs::metadata(adc).is_ok_and(|m| m.is_file())
                    && OpenOptions::new().read(true).open(adc).is_ok();
                if !readable_regular {
                    return Err(MonitorError::Unsupported(format!(
                        "{}: the Application Default Credentials file is not readable",
                        profile.name()
                    )));
                }
                result.insert("GOOGLE_APPLICATION_CREDENTIALS".to_owned(), adc.to_owned());
            }
        } else {
            result.remove("GOOGLE_APPLICATION_CREDENTIALS");
        }

        Ok(result)
    }

    /// Collects the current process environment into a deterministic `BTreeMap`.
    pub fn inherited_env() -> BTreeMap<String, String> {
        std::env::vars().collect()
    }

    /// Generates the macOS GUI Terminal `.command` launch script, matching `LaunchCommand.swift`.
    pub fn script(
        profile: &Profile,
        executable: &str,
        arguments: &[String],
        working_directory: &str,
    ) -> Result<String, MonitorError> {
        let _ = Self::environment(profile, &BTreeMap::new())?;
        if profile.discovery_note.is_some()
            || profile.is_vertex
            || profile.config_directory.is_empty()
            || !executable.starts_with('/')
            || !working_directory.starts_with('/')
            || executable.as_bytes().contains(&0)
            || working_directory.as_bytes().contains(&0)
            || profile.config_directory.as_bytes().contains(&0)
            || arguments.iter().any(|a| a.as_bytes().contains(&0))
        {
            return Err(MonitorError::Unsupported(
                "This profile cannot be launched safely. Import its config folder or choose a subscription profile."
                    .to_owned(),
            ));
        }

        let mut env_args: Vec<String> = CLEARED_ENVIRONMENT
            .iter()
            .map(|key| format!("-u {}", Self::quote(key)))
            .collect();
        if profile.auth_kind != ProfileAuthKind::Vertex {
            env_args.push(format!(
                "-u {}",
                Self::quote("GOOGLE_APPLICATION_CREDENTIALS")
            ));
        }
        let env_unset = env_args.join(" ");

        let config = if profile.auth_kind == ProfileAuthKind::Codex {
            format!(
                " {}",
                Self::quote(&format!("CODEX_HOME={}", profile.config_directory))
            )
        } else if profile.command == "claude" {
            String::new()
        } else {
            format!(
                " {}",
                Self::quote(&format!("CLAUDE_CONFIG_DIR={}", profile.config_directory))
            )
        };

        let quoted_args = arguments
            .iter()
            .map(|a| Self::quote(a))
            .collect::<Vec<_>>()
            .join(" ");
        let exec_line = if quoted_args.is_empty() {
            format!(
                "exec /usr/bin/env {env_unset}{config} {}",
                Self::quote(executable)
            )
        } else {
            format!(
                "exec /usr/bin/env {env_unset}{config} {} {quoted_args}",
                Self::quote(executable)
            )
        };

        Ok(format!(
            "#!/bin/zsh\n\
             # Created only after an explicit action in Claudock. Contains no credentials.\n\
             cd -- {} || exit 1\n\
             /bin/rm -f -- \"$0\"\n\
             {exec_line}\n",
            Self::quote(working_directory)
        ))
    }

    /// Replaces the current process directly via POSIX `execve` — zero intermediate shell.
    pub fn exec(
        executable: &str,
        arguments: &[String],
        environment: &BTreeMap<String, String>,
    ) -> io::Error {
        if !executable.starts_with('/')
            || executable.as_bytes().contains(&0)
            || arguments.iter().any(|a| a.as_bytes().contains(&0))
            || environment.iter().any(|(k, v)| {
                k.is_empty()
                    || k.contains('=')
                    || k.as_bytes().contains(&0)
                    || v.as_bytes().contains(&0)
            })
        {
            return io::Error::new(
                io::ErrorKind::InvalidInput,
                "The launch environment contains an invalid value.",
            );
        }
        let _ = io::stdout().flush();
        let _ = io::stderr().flush();
        Command::new(executable)
            .args(arguments)
            .env_clear()
            .envs(environment)
            .exec()
    }
}

fn validate_vertex_settings(
    config_directory: &str,
    vertex: &VertexConfiguration,
) -> Result<(), MonitorError> {
    let unsupported = || {
        MonitorError::Unsupported(
            "Vertex config settings contain an unsupported authentication or provider override."
                .to_owned(),
        )
    };
    for name in ["settings.json", "settings.local.json"] {
        let path = Path::new(config_directory).join(name);
        let Some(data) = read_bounded_regular(&path, MAX_VERTEX_SETTINGS_BYTES) else {
            continue;
        };
        let Ok(root) = serde_json::from_slice::<Value>(&data) else {
            return Err(unsupported());
        };
        let Some(obj) = root.as_object() else {
            return Err(unsupported());
        };
        let Some(env_val) = obj.get("env") else {
            continue;
        };
        let Some(env_obj) = env_val.as_object() else {
            return Err(unsupported());
        };
        for (key, value) in env_obj {
            if key == "ANTHROPIC_VERTEX_BASE_URL"
                || key == "CLAUDE_CODE_SKIP_VERTEX_AUTH"
                || key.starts_with("VERTEX_REGION_CLAUDE_")
            {
                if value.as_str() != Some("") {
                    return Err(unsupported());
                }
            } else if key == "ANTHROPIC_VERTEX_PROJECT_ID"
                || key == "GOOGLE_CLOUD_PROJECT"
                || key == "CLOUD_ML_PROJECT"
            {
                let Some(text) = value.as_str() else {
                    return Err(unsupported());
                };
                if !text.is_empty() && text != vertex.project {
                    return Err(unsupported());
                }
            } else if key == "CLOUD_ML_REGION" {
                let Some(text) = value.as_str() else {
                    return Err(unsupported());
                };
                if !text.is_empty() && text != vertex.region {
                    return Err(unsupported());
                }
            }
        }
    }
    Ok(())
}

/// Reads a bounded regular file without blocking on FIFOs or devices. Returns `None` if absent,
/// non-regular, unreadable, or larger than `limit` bytes.
pub(crate) fn read_bounded_regular(path: &Path, limit: usize) -> Option<Vec<u8>> {
    let cpath = CString::new(path.as_os_str().as_bytes()).ok()?;
    let fd = unsafe {
        libc::open(
            cpath.as_ptr(),
            libc::O_RDONLY | libc::O_NONBLOCK | libc::O_CLOEXEC,
        )
    };
    if fd < 0 {
        return None;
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
    let mut info: libc::stat = unsafe { std::mem::zeroed() };
    if unsafe { libc::fstat(fd, &mut info) } != 0
        || (info.st_mode & libc::S_IFMT) != libc::S_IFREG
        || info.st_size < 0
        || info.st_size as usize > limit
    {
        return None;
    }
    let mut data = Vec::with_capacity((info.st_size as usize).min(65_536));
    let mut buf = [0u8; 65_536];
    loop {
        let n = unsafe { libc::read(fd, buf.as_mut_ptr().cast(), buf.len()) };
        if n < 0 {
            if io::Error::last_os_error().raw_os_error() == Some(libc::EINTR) {
                continue;
            }
            return None;
        }
        if n == 0 {
            return Some(data);
        }
        if data.len().saturating_add(n as usize) > limit {
            return None;
        }
        data.extend_from_slice(&buf[..n as usize]);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn environment_isolates_conflicting_vars_and_handles_default_vertex_and_codex() {
        let dir = tempfile::tempdir().unwrap();
        let default_dir = dir.path().join(".claude");
        let work_dir = dir.path().join("work");
        let vertex_dir = dir.path().join("vertex");
        let codex_dir = dir.path().join("codex");
        for d in [&default_dir, &work_dir, &vertex_dir, &codex_dir] {
            fs::create_dir_all(d).unwrap();
        }
        let adc_file = dir.path().join("adc.json");
        fs::write(&adc_file, "{}").unwrap();
        fs::set_permissions(&adc_file, fs::Permissions::from_mode(0o600)).unwrap();

        let inherited: BTreeMap<String, String> = [
            ("PATH", "/usr/bin:/bin"),
            ("KEEP_ME", "yes"),
            ("ANTHROPIC_API_KEY", "bad-key"),
            ("ANTHROPIC_AUTH_TOKEN", "bad-token"),
            ("CLAUDE_CODE_OAUTH_TOKEN", "bad-oauth"),
            ("CLAUDE_CONFIG_DIR", "/elsewhere"),
            ("CLAUDE_CODE_USE_BEDROCK", "1"),
            ("CLAUDE_CODE_USE_GATEWAY", "1"),
            ("ANTHROPIC_MODEL", "other"),
            ("CLAUDE_CODE_SUBAGENT_MODEL", "other-sub"),
            ("CLAUDECODE", "1"),
            ("OPENAI_API_KEY", "sk-openai-bad"),
            ("CODEX_HOME", "/other/codex"),
            ("ANTHROPIC_VERTEX_BASE_URL", "https://bad.invalid"),
            ("CLAUDE_CODE_SKIP_VERTEX_AUTH", "1"),
            ("VERTEX_REGION_CLAUDE_SONNET", "global"),
            ("GOOGLE_CLOUD_PROJECT", "wrong-proj"),
            ("GOOGLE_APPLICATION_CREDENTIALS", "/tmp/inherited-adc.json"),
        ]
        .into_iter()
        .map(|(k, v)| (k.to_owned(), v.to_owned()))
        .collect();

        // Default claude profile leaves CLAUDE_CONFIG_DIR unset.
        let default_profile = Profile::new("claude", default_dir.to_str().unwrap());
        let env_default = LaunchCommand::environment(&default_profile, &inherited).unwrap();
        assert_eq!(env_default.get("KEEP_ME").map(String::as_str), Some("yes"));
        assert!(!env_default.contains_key("CLAUDE_CONFIG_DIR"));
        assert!(!env_default.contains_key("ANTHROPIC_API_KEY"));
        assert!(!env_default.contains_key("CLAUDECODE"));
        assert!(!env_default.contains_key("OPENAI_API_KEY"));
        assert!(!env_default.contains_key("CODEX_HOME"));
        assert!(!env_default.contains_key("GOOGLE_APPLICATION_CREDENTIALS"));

        // Named subscription profile sets CLAUDE_CONFIG_DIR.
        let mut work_profile = Profile::new("claude-alpha", work_dir.to_str().unwrap());
        work_profile.managed = true;
        let env_work = LaunchCommand::environment(&work_profile, &inherited).unwrap();
        assert_eq!(
            env_work.get("CLAUDE_CONFIG_DIR").map(String::as_str),
            Some(work_dir.to_str().unwrap())
        );
        assert!(!env_work.contains_key("CLAUDE_CODE_SUBAGENT_MODEL"));
        assert!(!env_work.contains_key("CLAUDE_CODE_USE_GATEWAY"));

        // Vertex profile with explicit --adc sets ADC & overrides GOOGLE_CLOUD_PROJECT.
        let mut vx_profile = Profile::new("claude-cloud", vertex_dir.to_str().unwrap());
        vx_profile.managed = true;
        vx_profile.auth_kind = ProfileAuthKind::Vertex;
        vx_profile.vertex = Some(
            VertexConfiguration::new(
                "example-project",
                "us-east5",
                Some(adc_file.to_string_lossy().into_owned()),
            )
            .unwrap(),
        );
        let env_vx = LaunchCommand::environment(&vx_profile, &inherited).unwrap();
        assert_eq!(
            env_vx.get("CLAUDE_CODE_USE_VERTEX").map(String::as_str),
            Some("1")
        );
        assert_eq!(
            env_vx
                .get("ANTHROPIC_VERTEX_PROJECT_ID")
                .map(String::as_str),
            Some("example-project")
        );
        assert_eq!(
            env_vx.get("CLOUD_ML_REGION").map(String::as_str),
            Some("us-east5")
        );
        assert_eq!(
            env_vx.get("GOOGLE_CLOUD_PROJECT").map(String::as_str),
            Some("example-project")
        );
        assert_eq!(
            env_vx
                .get("GOOGLE_APPLICATION_CREDENTIALS")
                .map(String::as_str),
            Some(adc_file.to_str().unwrap())
        );
        assert!(!env_vx.contains_key("ANTHROPIC_VERTEX_BASE_URL"));
        assert!(!env_vx.contains_key("CLAUDE_CODE_SKIP_VERTEX_AUTH"));
        assert!(!env_vx.contains_key("VERTEX_REGION_CLAUDE_SONNET"));

        // Vertex profile without --adc preserves inherited GOOGLE_APPLICATION_CREDENTIALS.
        vx_profile.vertex =
            Some(VertexConfiguration::new("example-project", "us-east5", None).unwrap());
        let env_vx_no_adc = LaunchCommand::environment(&vx_profile, &inherited).unwrap();
        assert_eq!(
            env_vx_no_adc
                .get("GOOGLE_APPLICATION_CREDENTIALS")
                .map(String::as_str),
            Some("/tmp/inherited-adc.json")
        );

        // Vertex rejects conflicting settings.json override.
        fs::write(
            vertex_dir.join("settings.json"),
            r#"{"env":{"ANTHROPIC_VERTEX_PROJECT_ID":"other-project"}}"#,
        )
        .unwrap();
        assert!(LaunchCommand::environment(&vx_profile, &inherited).is_err());

        // Codex profile sets CODEX_HOME and leaves CLAUDE_CONFIG_DIR unset.
        let mut cx_profile = Profile::new("codex-studio", codex_dir.to_str().unwrap());
        cx_profile.managed = true;
        cx_profile.auth_kind = ProfileAuthKind::Codex;
        let env_cx = LaunchCommand::environment(&cx_profile, &inherited).unwrap();
        assert_eq!(
            env_cx.get("CODEX_HOME").map(String::as_str),
            Some(codex_dir.to_str().unwrap())
        );
        assert!(!env_cx.contains_key("CLAUDE_CONFIG_DIR"));
        assert!(!env_cx.contains_key("OPENAI_API_KEY"));
    }

    #[test]
    fn launch_script_quotes_arguments_and_unsets_environment() {
        let dir = tempfile::tempdir().unwrap();
        let default_profile = Profile::new("claude", dir.path().to_str().unwrap());
        let script = LaunchCommand::script(
            &default_profile,
            "/usr/local/bin/claudock",
            &["auth".to_owned(), "login".to_owned()],
            "/tmp",
        )
        .unwrap();
        assert!(script.starts_with("#!/bin/zsh\n"));
        assert!(script.contains("-u 'CLAUDE_CONFIG_DIR'"));
        assert!(!script.contains("CLAUDE_CONFIG_DIR="));
        assert!(script.contains("-u 'CLAUDE_CODE_OAUTH_TOKEN'"));
        assert!(script.contains("'/usr/local/bin/claudock' 'auth' 'login'"));

        let named = Profile::new("claude-alpha", dir.path().to_str().unwrap());
        let path_arg = "/tmp/project '$()/session.jsonl".to_owned();
        let script2 = LaunchCommand::script(
            &named,
            "/usr/local/bin/claudock",
            &[
                "--resume".to_owned(),
                path_arg.clone(),
                "--fork-session".to_owned(),
            ],
            "/tmp",
        )
        .unwrap();
        assert!(script2.contains(&format!("'CLAUDE_CONFIG_DIR={}'", dir.path().display())));
        assert!(script2.contains(&format!(
            "'--resume' {} '--fork-session'",
            LaunchCommand::quote(&path_arg)
        )));
    }
}
