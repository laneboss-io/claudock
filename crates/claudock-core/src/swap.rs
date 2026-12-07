use crate::credentials::CredentialStore;
use crate::endpoint_launch::{ClaudeCommandLine, SessionContext};
use crate::launch::{CLEARED_ENVIRONMENT, read_bounded_regular};
use crate::profile::{Profile, ProfileAuthKind, ProfileStore, valid_path};
use crate::usage::{UsageClient, UsageSnapshot};
use chrono::{DateTime, SecondsFormat, Utc};
use serde_json::json;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};
use uuid::Uuid;

const DEFAULT_PROMPT: &str = "Continue the same session from where it stopped.";
const DEFAULT_MAX_USED: f64 = 85.0;
const MAX_TRANSCRIPT_BYTES: usize = 64 * 1_048_576;

const DISALLOWED_VENDOR_SESSION_OPTIONS: &[&str] = &[
    "-c",
    "--continue",
    "-r",
    "--resume",
    "--session-id",
    "--fork-session",
    "--teleport",
    "--cloud",
    "--remote",
    "--from-pr",
];

#[derive(Debug, Clone, PartialEq)]
pub struct SwapOptions {
    pub from: String,
    pub session: Option<String>,
    pub continued: bool,
    pub cwd: Option<String>,
    pub prompt: String,
    pub max_used: f64,
    pub dry_run: bool,
    pub exclude: HashSet<String>,
    pub prefer: HashMap<String, usize>,
    pub vendor_args: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SwapError {
    /// Usage / argument / directory error (exit 2).
    Invalid(String),
    /// No eligible profile found under threshold with shared history (exit 3).
    NoCandidate(String),
    /// Runtime error (missing profile, unreadable session, usage fetch failure) (exit 1).
    Failed(String),
}

impl SwapError {
    pub fn exit_code(&self) -> u8 {
        match self {
            Self::Failed(_) => 1,
            Self::Invalid(_) => 2,
            Self::NoCandidate(_) => 3,
        }
    }
}

impl fmt::Display for SwapError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Invalid(msg) | Self::NoCandidate(msg) | Self::Failed(msg) => f.write_str(msg),
        }
    }
}

impl std::error::Error for SwapError {}

#[derive(Debug, Clone, PartialEq)]
pub struct SwapPlan {
    pub from_name: String,
    pub target: Profile,
    pub session_id: String,
    pub cwd: String,
    pub peak_used: f64,
    pub threshold: f64,
    pub vendor_args: Vec<String>,
    pub dry_run: bool,
}

impl SwapPlan {
    pub fn notice(&self) -> String {
        format!(
            "resuming from {} on {}: tightest window {}% used (< {}%)",
            self.from_name,
            self.target.name(),
            format_percent(self.peak_used),
            format_percent(self.threshold)
        )
    }

    pub fn dry_run_json(&self, self_executable: &str) -> String {
        let mut argv = vec![
            self_executable.to_owned(),
            "run".to_owned(),
            self.target.name(),
            "--".to_owned(),
        ];
        argv.extend(self.vendor_args.iter().cloned());
        json!({
            "argv": argv,
            "cwd": self.cwd,
        })
        .to_string()
    }
}

fn valid_swap_name(name: &str) -> bool {
    !name.is_empty()
        && !name.to_ascii_lowercase().starts_with("sk-")
        && !name.starts_with('-')
        && name
            .chars()
            .all(|c| c.is_alphanumeric() || c == '_' || c == '-')
}

pub fn parse_swap_args(args: &[String]) -> Result<SwapOptions, SwapError> {
    let mut from = String::new();
    let mut session: Option<String> = None;
    let mut continued = false;
    let mut cwd: Option<String> = None;
    let mut prompt = DEFAULT_PROMPT.to_owned();
    let mut max_used = DEFAULT_MAX_USED;
    let mut dry_run = false;
    let mut exclude: HashSet<String> = HashSet::new();
    let mut prefer: HashMap<String, usize> = HashMap::new();
    let mut vendor_args: Vec<String> = Vec::new();
    let mut seen: HashSet<&str> = HashSet::new();

    let mut i = 0usize;
    while i < args.len() {
        let opt = args[i].as_str();
        if opt == "--" {
            vendor_args = args[i + 1..].to_vec();
            break;
        }
        if opt == "--continue" || opt == "--dry-run" {
            if !seen.insert(opt) {
                return Err(SwapError::Invalid(
                    "A profile swap option was repeated.".to_owned(),
                ));
            }
            if opt == "--continue" {
                continued = true;
            } else {
                dry_run = true;
            }
            i += 1;
            continue;
        }
        if !matches!(
            opt,
            "--from" | "--session" | "--cwd" | "--max-used" | "--exclude" | "--prefer" | "--prompt"
        ) {
            return Err(SwapError::Invalid(
                "Use: claudock profile swap --from NAME (--session ID | --continue) [--cwd DIR] [--max-used PCT] [--exclude NAME] [--prefer NAME] [--prompt TEXT] [--dry-run] [-- CLAUDE_ARGS...]."
                    .to_owned(),
            ));
        }
        let repeatable = matches!(opt, "--exclude" | "--prefer");
        if i + 1 >= args.len() || (!repeatable && !seen.insert(opt)) {
            return Err(SwapError::Invalid(
                "A profile swap option is repeated or missing its value.".to_owned(),
            ));
        }
        let value = &args[i + 1];
        i += 2;
        match opt {
            "--from" | "--exclude" | "--prefer" => {
                if !valid_swap_name(value) {
                    return Err(SwapError::Invalid(
                        "Profile swap requires valid profile names.".to_owned(),
                    ));
                }
                match opt {
                    "--from" => from = value.clone(),
                    "--exclude" => {
                        exclude.insert(value.clone());
                    }
                    "--prefer" => {
                        if prefer.contains_key(value) {
                            return Err(SwapError::Invalid(
                                "A preferred profile was repeated.".to_owned(),
                            ));
                        }
                        let rank = prefer.len();
                        prefer.insert(value.clone(), rank);
                    }
                    _ => unreachable!(),
                }
            }
            "--session" => {
                if Uuid::parse_str(value).is_err() {
                    return Err(SwapError::Invalid(
                        "--session requires an existing session UUID.".to_owned(),
                    ));
                }
                session = Some(value.clone());
            }
            "--cwd" => cwd = Some(value.clone()),
            "--prompt" => prompt = value.clone(),
            "--max-used" => {
                let parsed = value
                    .parse::<f64>()
                    .ok()
                    .filter(|v| v.is_finite() && (0.0..=100.0).contains(v));
                let Some(num) = parsed else {
                    return Err(SwapError::Invalid(
                        "--max-used requires a finite percentage from 0 to 100.".to_owned(),
                    ));
                };
                max_used = num;
            }
            _ => unreachable!(),
        }
    }

    if from.is_empty() || continued == session.is_some() {
        return Err(SwapError::Invalid(
            "Profile swap requires --from and exactly one of --session or --continue.".to_owned(),
        ));
    }

    for opt in ClaudeCommandLine::options(&vendor_args) {
        if DISALLOWED_VENDOR_SESSION_OPTIONS.contains(&opt.name.as_str()) {
            return Err(SwapError::Invalid(
                "Vendor arguments cannot change the session selected for profile swap.".to_owned(),
            ));
        }
    }

    Ok(SwapOptions {
        from,
        session,
        continued,
        cwd,
        prompt,
        max_used,
        dry_run,
        exclude,
        prefer,
        vendor_args,
    })
}

/// Plans a profile swap using live fresh usage reads (`CredentialStore` + `UsageClient`).
pub fn plan_swap<W>(
    options: &SwapOptions,
    home: impl AsRef<Path>,
    inherited_env: &BTreeMap<String, String>,
    now: DateTime<Utc>,
    warn: W,
) -> Result<SwapPlan, SwapError>
where
    W: FnMut(&str),
{
    let home_ref = home.as_ref();
    plan_swap_with(
        options,
        home_ref,
        inherited_env,
        now,
        |profile| {
            let creds = CredentialStore::read(profile, home_ref)
                .map_err(|e| format!("{}: {e}", profile.name()))?;
            UsageClient::fetch(&creds).map_err(|e| format!("{}: {e}", profile.name()))
        },
        warn,
    )
}

struct QuotaWindow {
    used: f64,
    reset: Option<DateTime<Utc>>,
}

struct SwapCandidate {
    profile: Profile,
    peak: f64,
    windows: Vec<QuotaWindow>,
}

/// Plans a profile swap with an injectable fresh-usage reader for deterministic unit tests.
pub fn plan_swap_with<F, W>(
    options: &SwapOptions,
    home: impl AsRef<Path>,
    inherited_env: &BTreeMap<String, String>,
    now: DateTime<Utc>,
    mut fetch_usage: F,
    mut warn: W,
) -> Result<SwapPlan, SwapError>
where
    F: FnMut(&Profile) -> Result<UsageSnapshot, String>,
    W: FnMut(&str),
{
    let home = home.as_ref();
    let cwd_raw = match &options.cwd {
        Some(dir) => PathBuf::from(dir),
        None => std::env::current_dir().map_err(|_| {
            SwapError::Invalid("The profile swap working directory cannot be resolved.".to_owned())
        })?,
    };
    let cwd_abs = fs::canonicalize(&cwd_raw).map_err(|_| {
        SwapError::Invalid("The profile swap working directory cannot be resolved.".to_owned())
    })?;
    let cwd_meta = fs::metadata(&cwd_abs).map_err(|_| {
        SwapError::Invalid("The profile swap working directory must be a directory.".to_owned())
    })?;
    if !cwd_meta.is_dir() {
        return Err(SwapError::Invalid(
            "The profile swap working directory must be a directory.".to_owned(),
        ));
    }
    let cwd = cwd_abs.to_string_lossy().into_owned();

    let from = ProfileStore::resolve(&options.from, home)
        .ok()
        .flatten()
        .ok_or_else(|| SwapError::Failed("cannot select the previous Claude profile".to_owned()))?;
    if from.auth_kind == ProfileAuthKind::Codex
        || !valid_swap_name(&from.name())
        || !valid_path(&from.config_directory)
    {
        return Err(SwapError::Failed(
            "cannot select the previous Claude profile".to_owned(),
        ));
    }

    let isolated = isolate_env_for_context(inherited_env);
    let source_ctx = SessionContext::new(&from.config_directory, &isolated, &cwd);
    let session_id = if options.continued {
        let path = source_ctx.continued(false, false).ok_or_else(|| {
            SwapError::Failed(format!(
                "{}: no session to continue in this directory",
                from.name()
            ))
        })?;
        Path::new(&path)
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("")
            .to_owned()
    } else {
        options.session.clone().unwrap_or_default()
    };

    let sources = source_ctx.resumed(&session_id);
    let Some(first_source) = sources.first() else {
        return Err(SwapError::Failed(format!(
            "{}: the requested session is not readable",
            from.name()
        )));
    };
    let source_bytes = read_bounded_regular(Path::new(first_source), MAX_TRANSCRIPT_BYTES)
        .ok_or_else(|| {
            SwapError::Failed(format!(
                "{}: the requested session is not readable",
                from.name()
            ))
        })?;

    let profiles = ProfileStore::load(home)
        .map_err(|_| SwapError::Failed("cannot read profiles for swap".to_owned()))?;

    let mut candidates: Vec<SwapCandidate> = Vec::new();
    let mut first_fetch_error: Option<String> = None;

    for profile in profiles {
        if !profile.supports_subscription_usage() {
            continue;
        }
        if !valid_swap_name(&profile.name()) || !valid_path(&profile.config_directory) {
            return Err(SwapError::Failed(
                "the profile swap registry contains an unsafe profile".to_owned(),
            ));
        }
        if profile.command == from.command
            || profile.config_directory == from.config_directory
            || options.exclude.contains(&profile.name())
            || options.exclude.contains(&profile.command)
        {
            continue;
        }
        let snapshot = match fetch_usage(&profile) {
            Ok(snap) => snap,
            Err(err) => {
                warn(&format!("{}: skipped; {err}", profile.name()));
                if first_fetch_error.is_none() {
                    first_fetch_error = Some(err);
                }
                continue;
            }
        };
        let gov = snapshot.governing_windows();
        let mut windows = Vec::with_capacity(gov.len());
        let mut peak = 0.0_f64;
        for w in gov {
            let used = if w.resets_at.is_some_and(|at| at <= now) {
                0.0
            } else {
                w.percent
            };
            if used > peak {
                peak = used;
            }
            windows.push(QuotaWindow {
                used,
                reset: w.resets_at,
            });
        }
        candidates.push(SwapCandidate {
            profile,
            peak,
            windows,
        });
    }

    if candidates.is_empty()
        && let Some(err) = first_fetch_error
    {
        return Err(SwapError::Failed(err));
    }

    let pref_rank = |p: &Profile| -> usize {
        options
            .prefer
            .get(&p.name())
            .or_else(|| options.prefer.get(&p.command))
            .copied()
            .unwrap_or(options.prefer.len())
    };
    candidates.sort_by(|a, b| {
        a.peak
            .total_cmp(&b.peak)
            .then_with(|| pref_rank(&a.profile).cmp(&pref_rank(&b.profile)))
            .then_with(|| a.profile.name().cmp(&b.profile.name()))
    });

    let mut chosen: Option<&SwapCandidate> = None;
    let mut room_without_history = false;
    for candidate in &candidates {
        if candidate.peak >= options.max_used {
            continue;
        }
        // Destination must already have access to the exact transcript — never copy files!
        let target_ctx = SessionContext::new(&candidate.profile.config_directory, &isolated, &cwd);
        let shared = target_ctx.resumed(&session_id).into_iter().any(|path| {
            read_bounded_regular(Path::new(&path), MAX_TRANSCRIPT_BYTES)
                .is_some_and(|bytes| bytes == source_bytes)
        });
        if shared {
            chosen = Some(candidate);
            break;
        }
        room_without_history = true;
    }

    let Some(winner) = chosen else {
        let mut message = format!(
            "no profile under {}% with the same session history",
            format_percent(options.max_used)
        );
        if room_without_history {
            message.push_str("; profiles with room do not share this session's current transcript");
        } else {
            let mut next: Option<DateTime<Utc>> = None;
            for candidate in &candidates {
                let mut available: Option<DateTime<Utc>> = None;
                let mut known = options.max_used > 0.0;
                for w in &candidate.windows {
                    if w.used >= options.max_used {
                        match w.reset {
                            None => known = false,
                            Some(at) => {
                                if available.is_none_or(|prev| at > prev) {
                                    available = Some(at);
                                }
                            }
                        }
                    }
                }
                if known
                    && let Some(avail) = available
                    && next.is_none_or(|prev| avail < prev)
                {
                    next = Some(avail);
                }
            }
            match next {
                Some(at) => {
                    message.push_str("; next reset ");
                    message.push_str(&at.to_rfc3339_opts(SecondsFormat::Secs, true));
                }
                None => message.push_str("; next reset unknown"),
            }
        }
        return Err(SwapError::NoCandidate(message));
    };

    let mut vendor_args = vec![
        "-p".to_owned(),
        "--resume".to_owned(),
        session_id.clone(),
        options.prompt.clone(),
    ];
    vendor_args.extend(options.vendor_args.iter().cloned());

    Ok(SwapPlan {
        from_name: from.name(),
        target: winner.profile.clone(),
        session_id,
        cwd,
        peak_used: winner.peak,
        threshold: options.max_used,
        vendor_args,
        dry_run: options.dry_run,
    })
}

fn isolate_env_for_context(inherited: &BTreeMap<String, String>) -> BTreeMap<String, String> {
    let mut env = inherited.clone();
    for key in CLEARED_ENVIRONMENT {
        env.remove(*key);
    }
    env.retain(|k, _| !k.starts_with("OPENAI_") && !k.starts_with("CODEX_"));
    env
}

fn format_percent(val: f64) -> String {
    if (val - val.round()).abs() < 1e-9 {
        format!("{}", val.round() as i64)
    } else {
        let s = format!("{val:.2}");
        s.trim_end_matches('0').trim_end_matches('.').to_owned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::endpoint_launch::EndpointSession;
    use crate::profile::ProfileManager;
    use crate::usage::UsageWindow;
    use chrono::Duration as ChronoDuration;

    fn snapshot_at(now: DateTime<Utc>, session_pct: f64, weekly_pct: f64) -> UsageSnapshot {
        UsageSnapshot {
            extra_usage_enabled: false,
            extra_usage_percent: None,
            fetched_at: now,
            windows: vec![
                UsageWindow {
                    id: "five_hour".to_owned(),
                    title: "5-hour session".to_owned(),
                    percent: session_pct,
                    resets_at: Some(now + ChronoDuration::hours(2)),
                },
                UsageWindow {
                    id: "seven_day".to_owned(),
                    title: "Weekly · all models".to_owned(),
                    percent: weekly_pct,
                    resets_at: Some(now + ChronoDuration::days(3)),
                },
            ],
        }
    }

    #[test]
    fn swap_parsing_validation_and_prefer_tie_breaking() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path();
        let work = dir.path().join("project");
        fs::create_dir_all(&work).unwrap();

        let alpha = ProfileManager::add("alpha", None, home).unwrap();
        let _beta = ProfileManager::add("beta", None, home).unwrap();
        let _gamma = ProfileManager::add("gamma", None, home).unwrap();

        // Create a shared session transcript under ~/.claude/projects/<slug>/<id>.jsonl.
        let canonical = SessionContext::real_path(work.to_str().unwrap());
        let slug = EndpointSession::project_folder_name(&canonical);
        let proj = Path::new(&alpha.config_directory)
            .join("projects")
            .join(&slug);
        fs::create_dir_all(&proj).unwrap();
        let session_id = Uuid::new_v4().to_string();
        let transcript = format!(
            "{{\"parentUuid\":null,\"type\":\"user\",\"uuid\":\"u1\",\"sessionId\":\"{session_id}\",\"cwd\":\"{canonical}\",\"message\":{{\"role\":\"user\",\"content\":\"hello\"}}}}\n"
        );
        fs::write(proj.join(format!("{session_id}.jsonl")), &transcript).unwrap();

        // Reject session-changing vendor args.
        assert!(matches!(
            parse_swap_args(&[
                "--from".into(),
                "alpha".into(),
                "--continue".into(),
                "--".into(),
                "--resume".into(),
                "other".into(),
            ]),
            Err(SwapError::Invalid(_))
        ));

        // Tie between beta (20%) and gamma (20%), with --prefer gamma -> gamma wins!
        let opts = parse_swap_args(&[
            "--from".into(),
            "alpha".into(),
            "--continue".into(),
            "--cwd".into(),
            work.to_str().unwrap().to_owned(),
            "--prefer".into(),
            "gamma".into(),
            "--exclude".into(),
            "default".into(),
            "--max-used".into(),
            "85".into(),
            "--dry-run".into(),
            "--".into(),
            "--model".into(),
            "sonnet".into(),
        ])
        .unwrap();

        let now = DateTime::from_timestamp(1_800_000_000, 0).unwrap();
        let env = BTreeMap::new();
        let plan = plan_swap_with(
            &opts,
            home,
            &env,
            now,
            |p| match p.name().as_str() {
                "beta" => Ok(snapshot_at(now, 20.0, 10.0)),
                "gamma" => Ok(snapshot_at(now, 20.0, 15.0)),
                other => Err(format!("unexpected {other}")),
            },
            |_| {},
        )
        .unwrap();

        assert_eq!(plan.target.name(), "gamma");
        assert_eq!(plan.session_id, session_id);
        assert_eq!(plan.peak_used, 20.0);
        assert!(plan.dry_run);
        assert_eq!(
            plan.vendor_args,
            vec![
                "-p",
                "--resume",
                &session_id,
                DEFAULT_PROMPT,
                "--model",
                "sonnet"
            ]
        );
    }
}
