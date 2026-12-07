use chrono::{DateTime, Local, SecondsFormat, Utc};
use claudock_core::{
    AccountAvailability, CredentialStore, EndpointConfiguration, MonitorError, Profile,
    ProfileAuthKind, ProfileStore, UsageClient, UsageFetcher, UsageReading, UsageResult, VERSION,
};
use serde_json::{Value, json};
use std::cmp::Ordering;
use std::env;
use std::io::{self, Write};
use std::path::PathBuf;
use std::process::ExitCode;
use std::time::Duration;

const DEFAULT_MAX_AGE_SECS: u64 = 180;
const MAX_ALLOWED_MAX_AGE_SECS: u64 = 86_400;
const LOCK_WAIT_SECS: u64 = 30;

enum Command {
    Help,
    Version,
    ProfileList,
    Usage { max_age_secs: u64, json: bool },
    Available { max_age_secs: u64, names_only: bool },
}

fn main() -> ExitCode {
    let args: Vec<String> = env::args().skip(1).collect();
    match run(&args) {
        Ok(code) => code,
        Err((code, message)) => {
            write_error(&message);
            ExitCode::from(code)
        }
    }
}

fn run(args: &[String]) -> Result<ExitCode, (u8, String)> {
    let command = parse_command(args)
        .map_err(|msg| (2u8, format!("{msg} Run 'claudock help' for usage.")))?;
    match command {
        Command::Help => {
            println!("{HELP_TEXT}");
            Ok(ExitCode::SUCCESS)
        }
        Command::Version => {
            println!("Claudock {VERSION}");
            Ok(ExitCode::SUCCESS)
        }
        Command::ProfileList => {
            let home = home_dir().map_err(|m| (1u8, m))?;
            let profiles = ProfileStore::load(&home).map_err(|e| (1u8, e.to_string()))?;
            let mut out = io::stdout().lock();
            let _ = writeln!(out, "PROFILE\tSELECTOR\tKIND\tCONFIG_DIRECTORY\tENDPOINT");
            for profile in &profiles {
                let kind = profile_kind_label(profile);
                let endpoint = profile_endpoint_label(profile);
                let row = [
                    field(&profile.name()),
                    field(&profile.command),
                    field(kind),
                    field(&profile.config_directory),
                    field(&endpoint),
                ]
                .join("\t");
                let _ = writeln!(out, "{row}");
            }
            Ok(ExitCode::SUCCESS)
        }
        Command::Usage { max_age_secs, json } => {
            let home = home_dir().map_err(|m| (1u8, m))?;
            run_usage(&home, Duration::from_secs(max_age_secs), json)
        }
        Command::Available {
            max_age_secs,
            names_only,
        } => {
            let home = home_dir().map_err(|m| (1u8, m))?;
            run_available(&home, Duration::from_secs(max_age_secs), names_only)
        }
    }
}

fn parse_command(args: &[String]) -> Result<Command, String> {
    let Some(first) = args.first().map(String::as_str) else {
        return Ok(Command::Help);
    };
    match first {
        "help" | "--help" | "-h" => {
            if args.len() == 1 {
                Ok(Command::Help)
            } else {
                Err("Unknown command or unexpected arguments.".to_owned())
            }
        }
        "version" | "--version" => {
            if args.len() == 1 {
                Ok(Command::Version)
            } else {
                Err("Use 'claudock version'.".to_owned())
            }
        }
        "profile" => {
            if args.len() == 2 && args[1] == "list" {
                Ok(Command::ProfileList)
            } else {
                Err("Unknown command or unexpected arguments.".to_owned())
            }
        }
        "usage" => parse_usage_args(&args[1..]),
        "available" => parse_available_args(&args[1..]),
        _ => Err("Unknown command or unexpected arguments.".to_owned()),
    }
}

fn parse_usage_args(options: &[String]) -> Result<Command, String> {
    let mut json = false;
    let mut rest = Vec::with_capacity(options.len());
    let mut i = 0;
    while i < options.len() {
        let opt = &options[i];
        if opt == "--json" {
            if json {
                return Err(usage_syntax_error("usage"));
            }
            json = true;
            i += 1;
        } else if opt == "--max-age" {
            rest.push(opt.clone());
            if let Some(val) = options.get(i + 1) {
                rest.push(val.clone());
                i += 2;
            } else {
                i += 1;
            }
        } else {
            rest.push(opt.clone());
            i += 1;
        }
    }
    let max_age_secs = parse_max_age(&rest, "usage")?;
    Ok(Command::Usage { max_age_secs, json })
}

fn parse_available_args(options: &[String]) -> Result<Command, String> {
    let mut rest = options.to_vec();
    let mut names_only = false;
    if let Some(pos) = rest.iter().position(|o| o == "--names")
        && (pos == 0 || pos + 1 == rest.len())
    {
        names_only = true;
        rest.remove(pos);
    }
    let max_age_secs = parse_max_age(&rest, "available [--names]")?;
    Ok(Command::Available {
        max_age_secs,
        names_only,
    })
}

fn parse_max_age(options: &[String], command: &str) -> Result<u64, String> {
    match options {
        [] => Ok(DEFAULT_MAX_AGE_SECS),
        [flag] if flag == "--fresh" => Ok(0),
        [flag, raw] if flag == "--max-age" => {
            if raw.is_empty() || !raw.bytes().all(|b| b.is_ascii_digit()) {
                return Err("--max-age takes a whole number of seconds from 0 to 86400.".to_owned());
            }
            let secs = raw.parse::<u64>().map_err(|_| {
                "--max-age takes a whole number of seconds from 0 to 86400.".to_owned()
            })?;
            if secs > MAX_ALLOWED_MAX_AGE_SECS {
                return Err("--max-age takes a whole number of seconds from 0 to 86400.".to_owned());
            }
            Ok(secs)
        }
        _ => Err(usage_syntax_error(command)),
    }
}

fn usage_syntax_error(command: &str) -> String {
    format!(
        "Use 'claudock {command}', 'claudock {command} --max-age SECONDS', or 'claudock {command} --fresh'."
    )
}

fn home_dir() -> Result<PathBuf, String> {
    let home = env::var("HOME").map_err(|_| "Could not locate the home directory.".to_owned())?;
    if !home.starts_with('/') || home.as_bytes().contains(&0) {
        return Err("HOME must name an absolute directory.".to_owned());
    }
    Ok(PathBuf::from(home))
}

fn profile_kind_label(profile: &Profile) -> &'static str {
    if profile.discovery_note.is_some() {
        "needs-import"
    } else if profile.is_vertex {
        "vertex"
    } else {
        match profile.auth_kind {
            ProfileAuthKind::ApiKey => "api-key",
            ProfileAuthKind::ConsoleLogin => "console-login",
            ProfileAuthKind::Endpoint => "endpoint",
            ProfileAuthKind::Vertex => "vertex",
            ProfileAuthKind::Codex => "codex",
            ProfileAuthKind::Subscription => {
                if profile.managed {
                    "managed"
                } else {
                    "imported"
                }
            }
        }
    }
}

fn profile_endpoint_label(profile: &Profile) -> String {
    if let Some(ep) = &profile.endpoint {
        let mut text = format!("{} · {}", ep.host(), ep.model);
        if let Some(behaves) = &ep.behaves_as {
            text.push_str(" · behaves as ");
            text.push_str(behaves);
        }
        text
    } else if let Some(vx) = &profile.vertex {
        format!("{} · {}", vx.project, vx.region)
    } else {
        "-".to_owned()
    }
}

fn endpoint_note(endpoint: &EndpointConfiguration) -> String {
    format!(
        "third-party endpoint ({}, {}), billed per token by the provider; no quota to read.",
        endpoint.host(),
        endpoint.model
    )
}

fn subscription_reading(profile: &Profile, home: &PathBuf) -> Result<UsageReading, MonitorError> {
    let creds = CredentialStore::read(profile, home)?;
    let snapshot = UsageClient::fetch(&creds)?;
    Ok(UsageReading::from_snapshot(
        creds.subscription_plan(),
        snapshot,
    ))
}

fn run_usage(home: &PathBuf, max_age: Duration, as_json: bool) -> Result<ExitCode, (u8, String)> {
    let profiles = ProfileStore::load(home).map_err(|e| (1u8, e.to_string()))?;
    let mut fetcher = UsageFetcher::new(home, Duration::from_secs(LOCK_WAIT_SECS));
    let mut failed = false;
    let mut json_rows: Vec<Value> = Vec::new();
    let mut out = io::stdout().lock();

    if !as_json {
        let _ = writeln!(out, "PROFILE\tPLAN\tWINDOW\tUSED_PERCENT\tRESETS_UTC");
    }

    for profile in &profiles {
        let name = profile.name();
        if profile.discovery_note.is_some()
            || profile.is_vertex
            || profile.config_directory.is_empty()
            || profile.auth_kind == ProfileAuthKind::Codex
        {
            let note = "skipped; this profile does not support subscription usage.";
            if as_json {
                json_rows.push(json!({
                    "profile": name,
                    "command": profile.command,
                    "status": "skipped",
                    "note": note,
                }));
            } else {
                write_error(&format!("{}: {note}", field(&name)));
            }
            continue;
        }
        if profile.auth_kind == ProfileAuthKind::Endpoint {
            let note = profile
                .endpoint
                .as_ref()
                .map(endpoint_note)
                .unwrap_or_else(|| "third-party endpoint; no quota to read.".to_owned());
            if as_json {
                json_rows.push(json!({
                    "profile": name,
                    "command": profile.command,
                    "status": "skipped",
                    "note": note,
                }));
            } else {
                write_error(&format!("{}: {note}", field(&name)));
            }
            continue;
        }
        if profile.auth_kind != ProfileAuthKind::Subscription {
            let billing = match profile.auth_kind {
                ProfileAuthKind::Vertex => "Vertex AI profiles are billed by Google Cloud and have",
                ProfileAuthKind::ApiKey => "Console API key profiles are billed per token and have",
                ProfileAuthKind::ConsoleLogin => {
                    "Console login profiles are billed per token and have"
                }
                _ => "This profile has",
            };
            let note = format!(
                "skipped; {billing} no subscription limits. Set its balance with: claudock profile set-credit {name} AMOUNT"
            );
            if as_json {
                json_rows.push(json!({
                    "profile": name,
                    "command": profile.command,
                    "status": "skipped",
                    "note": note,
                }));
            } else {
                write_error(&format!("{}: {note}", field(&name)));
            }
            continue;
        }

        let result = fetcher.reading(profile, max_age, |p| subscription_reading(p, home));
        match result {
            UsageResult::Current(reading) => {
                if as_json {
                    json_rows.push(json!({
                        "profile": name,
                        "command": profile.command,
                        "status": "current",
                        "plan": reading.plan().display_name(),
                        "planKey": reading.plan().raw_name(),
                        "reading": reading,
                    }));
                } else {
                    for window in &reading.snapshot.windows {
                        let line = [
                            field(&name),
                            field(reading.plan().display_name()),
                            field(&window.title),
                            format!("{:.2}", window.percent),
                            format_reset(window.resets_at),
                        ]
                        .join("\t");
                        let _ = writeln!(out, "{line}");
                    }
                }
            }
            UsageResult::Cached(reading, reason) => {
                let note = format!(
                    "{}; showing reading from {}.",
                    stale_reason(&reason),
                    age_text(reading.snapshot.fetched_at)
                );
                if as_json {
                    json_rows.push(json!({
                        "profile": name,
                        "command": profile.command,
                        "status": "cached",
                        "plan": reading.plan().display_name(),
                        "planKey": reading.plan().raw_name(),
                        "reading": reading,
                        "note": note,
                        "errorCode": reason.code(),
                    }));
                } else {
                    write_error(&format!("{}: {note}", field(&name)));
                    for window in &reading.snapshot.windows {
                        let line = [
                            field(&name),
                            field(reading.plan().display_name()),
                            field(&window.title),
                            format!("{:.2}", window.percent),
                            format_reset(window.resets_at),
                        ]
                        .join("\t");
                        let _ = writeln!(out, "{line}");
                    }
                }
            }
            UsageResult::Failed(error) => {
                failed = true;
                if as_json {
                    json_rows.push(json!({
                        "profile": name,
                        "command": profile.command,
                        "status": "failed",
                        "errorCode": error.code(),
                        "error": error.to_string(),
                    }));
                } else {
                    write_error(&format!("{}: {error}", field(&name)));
                }
            }
        }
    }

    fetcher.finish();
    if as_json {
        let payload = json!({ "profiles": json_rows });
        let _ = writeln!(
            out,
            "{}",
            serde_json::to_string_pretty(&payload).unwrap_or_else(|_| "{}".to_owned())
        );
    }
    Ok(if failed {
        ExitCode::from(1)
    } else {
        ExitCode::SUCCESS
    })
}

struct AvailableRow {
    name: String,
    kind: &'static str,
    plan: &'static str,
    left: String,
    limit: String,
    resets: String,
    rank: f64,
}

fn run_available(
    home: &PathBuf,
    max_age: Duration,
    names_only: bool,
) -> Result<ExitCode, (u8, String)> {
    let profiles = ProfileStore::load(home).map_err(|e| (1u8, e.to_string()))?;
    let mut fetcher = UsageFetcher::new(home, Duration::from_secs(LOCK_WAIT_SECS));
    let now = Utc::now();
    let mut rows: Vec<AvailableRow> = Vec::new();
    let mut next_free: Option<(String, DateTime<Utc>)> = None;

    for profile in &profiles {
        if profile.discovery_note.is_some()
            || profile.is_vertex
            || profile.config_directory.is_empty()
            || profile.auth_kind == ProfileAuthKind::Codex
        {
            continue;
        }
        let name = profile.name();
        if profile.auth_kind == ProfileAuthKind::Endpoint {
            let note = profile
                .endpoint
                .as_ref()
                .map(endpoint_note)
                .unwrap_or_else(|| "third-party endpoint.".to_owned());
            write_error(&format!("{}: not listed; {note}", field(&name)));
            continue;
        }
        if profile.auth_kind.tracks_credit() {
            write_error(&format!(
                "{}: not listed; set its local credit or budget to track it: claudock profile set-credit {} AMOUNT",
                field(&name),
                field(&name)
            ));
            continue;
        }

        let result = fetcher.reading(profile, max_age, |p| subscription_reading(p, home));
        let (reading, error) = match result {
            UsageResult::Current(r) => (r, None),
            UsageResult::Cached(r, reason) => {
                write_error(&format!(
                    "{}: {}; using reading from {}.",
                    field(&name),
                    stale_reason(&reason),
                    age_text(r.snapshot.fetched_at)
                ));
                (r, Some(reason))
            }
            UsageResult::Failed(err) => {
                write_error(&format!("{}: not listed; {err}", field(&name)));
                continue;
            }
        };

        let status =
            AccountAvailability::classify(profile, Some(&reading.snapshot), error.as_ref(), now);
        let Some(headroom) = reading.snapshot.headroom(now) else {
            continue;
        };
        if !status.has_room() {
            if status == AccountAvailability::Full
                && let Some(at) = headroom.available_again
                && next_free.as_ref().is_none_or(|(_, prev)| at < *prev)
            {
                next_free = Some((name, at));
            }
            continue;
        }

        rows.push(AvailableRow {
            name,
            kind: "subscription",
            plan: reading.plan().display_name(),
            left: format!("{:.2}%", headroom.percent_left),
            limit: headroom.window.title,
            resets: format_reset(headroom.window.resets_at),
            rank: headroom.percent_left,
        });
    }

    fetcher.finish();
    rows.sort_by(|a, b| {
        b.rank
            .partial_cmp(&a.rank)
            .unwrap_or(Ordering::Equal)
            .then_with(|| a.name.cmp(&b.name))
    });

    let mut out = io::stdout().lock();
    if !names_only {
        let _ = writeln!(out, "PROFILE\tKIND\tPLAN\tLEFT\tTIGHTEST_LIMIT\tRESETS_UTC");
    }
    for row in &rows {
        if names_only {
            let _ = writeln!(out, "{}", field(&row.name));
        } else {
            let line = [
                field(&row.name),
                field(row.kind),
                field(row.plan),
                field(&row.left),
                field(&row.limit),
                field(&row.resets),
            ]
            .join("\t");
            let _ = writeln!(out, "{line}");
        }
    }

    if rows.is_empty() {
        let mut msg = "No profile has usage left.".to_owned();
        if let Some((who, at)) = next_free {
            msg.push_str(&format!(
                " {} is next free, at {}.",
                who,
                format_reset(Some(at))
            ));
        }
        write_error(&msg);
        return Ok(ExitCode::from(1));
    }
    Ok(ExitCode::SUCCESS)
}

fn format_reset(at: Option<DateTime<Utc>>) -> String {
    match at {
        Some(dt) => dt.to_rfc3339_opts(SecondsFormat::Secs, true),
        None => "unknown".to_owned(),
    }
}

fn stale_reason(reason: &MonitorError) -> String {
    match reason {
        MonitorError::RateLimited(Some(until)) => {
            let local = until.with_timezone(&Local);
            format!("rate limited until {}", local.format("%H:%M"))
        }
        MonitorError::UsageBusy => "another Claudock process is reading usage".to_owned(),
        other => {
            let text = other.to_string();
            text.strip_suffix('.').unwrap_or(&text).to_owned()
        }
    }
}

fn age_text(fetched_at: DateTime<Utc>) -> String {
    let elapsed_ms = (Utc::now() - fetched_at).num_milliseconds().max(0) as f64;
    let mins = ((elapsed_ms / 60_000.0).round() as i64).max(1);
    format!("{mins} min ago")
}

fn field(input: &str) -> String {
    input
        .chars()
        .map(|ch| if ch.is_control() { ' ' } else { ch })
        .collect()
}

fn write_error(message: &str) {
    let mut err = io::stderr().lock();
    let _ = writeln!(err, "claudock: {}", field(message));
}

const HELP_TEXT: &str = "\
Claudock — Claude Code profiles, together

Usage:
  claudock profile list
  claudock usage [--max-age SECONDS | --fresh] [--json]
  claudock available [--names] [--max-age SECONDS | --fresh]
  claudock version

Quota readings are shared in ~/Library/Application Support/Claudock/usage-cache.json,
and a reading younger than 180 seconds is printed without asking Claude again.
'--max-age SECONDS' (0 to 86400) sets that age; '--fresh' asks for new readings.
A profile that Claude rate-limits (HTTP 429) cools down before retrying.";
