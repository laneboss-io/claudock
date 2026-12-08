use chrono::{DateTime, Local, NaiveDate, SecondsFormat, Utc};
use claudock_core::{
    APICreditAmount, APICreditError, APICreditLaunch, APICreditLaunchError, APICreditStatus,
    APICreditStore, APIKeyStore, AccountAvailability, ClaudeExecutable, ConsoleAPIKey,
    ConsoleLogin, CredentialStore, CreditDecimal, EndpointAPIKey, EndpointConfiguration,
    EndpointKeyStore, EndpointLaunch, EndpointLaunchError, EndpointSession, EndpointSessionOutcome,
    InferenceTokenPolicy, InferenceTokenPolicyError, LaunchCommand, LaunchCredential,
    MintTokenError, MintTokenStore, MonitorError, Profile, ProfileAuthKind, ProfileKeychainItems,
    ProfileManager, ProfileStore, SharedProfileWorkspace, SharedWorkspaceSyncOptions,
    ShellIntegration, SwapOptions, UsageClient, UsageFetcher, UsageReading, UsageResult, VERSION,
    VertexConfiguration, is_control_or_format, parse_swap_args, plan_swap, shell_quote,
};
use serde_json::{Value, json};
use std::cmp::Ordering;
use std::env;
use std::fs;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::Duration;

const DEFAULT_MAX_AGE_SECS: u64 = 180;
const MAX_ALLOWED_MAX_AGE_SECS: u64 = 86_400;
const LOCK_WAIT_SECS: u64 = 30;
const SECRET_INPUT_LIMIT: usize = 4096;
const CROSS_PROVIDER_RESUME_FLAG: &str = "--allow-cross-provider-resume";
const CONSOLE_SIGN_IN_ARGS: &[&str] = &["auth", "login", "--console"];
const CLAUDE_AI_SIGN_IN_ARGS: &[&str] = &["auth", "login", "--claudeai"];

enum Command {
    Help,
    Version,
    RemovedAuto,
    ProfileList,
    ProfileImportShell,
    ProfileAdd {
        name: String,
        directory: Option<String>,
    },
    ProfileAddApiKey {
        name: String,
        directory: Option<String>,
    },
    ProfileAddConsoleLogin {
        name: String,
        directory: Option<String>,
    },
    ProfileAddVertex {
        name: String,
        vertex: VertexConfiguration,
        directory: Option<String>,
    },
    ProfileAddEndpoint {
        name: String,
        endpoint: EndpointConfiguration,
    },
    ProfileAddCodex {
        name: String,
        directory: Option<String>,
    },
    ProfileRename {
        selector: String,
        new_name: String,
    },
    ProfileRemove {
        selector: String,
    },
    ProfileSetKey {
        selector: String,
    },
    ProfileSetEndpoint {
        selector: String,
        url: Option<String>,
        model: Option<String>,
        /// `None` = unchanged, `Some(None)` = clear (`none`), `Some(Some(id))` = set.
        behaves_as: Option<Option<String>>,
    },
    ProfileSetCredit {
        selector: String,
        amount: CreditDecimal,
    },
    ProfileSetToken {
        selector: String,
        expires: Option<DateTime<Utc>>,
    },
    ProfileClearToken {
        selector: String,
    },
    ProfileSetupToken {
        selector: String,
    },
    ProfileTokens,
    ProfileLogin {
        selector: String,
        console: bool,
    },
    ProfileSwap {
        options: SwapOptions,
    },
    ProfileSync {
        dry_run: bool,
        json: bool,
        no_mcp_oauth: bool,
    },
    Run {
        selector: String,
        claude_args: Vec<String>,
        allow_cross_provider_resume: bool,
    },
    BoundLaunch {
        profile_id: String,
        service_name: String,
        login: bool,
        claude_args: Vec<String>,
    },
    ShellEnable,
    ShellDisable,
    ShellStatus,
    ShellProfileNames,
    RequireToken(Option<bool>),
    Usage {
        max_age_secs: u64,
        json: bool,
    },
    Available {
        max_age_secs: u64,
        names_only: bool,
    },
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
        Command::RemovedAuto => {
            let mut err = io::stderr().lock();
            let _ = writeln!(
                err,
                "Claudock Auto has been removed. Use 'claudock run PROFILE' to start Claude with a specific profile."
            );
            Ok(ExitCode::from(2))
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
        Command::ProfileImportShell => {
            let home = home_dir().map_err(|m| (1u8, m))?;
            let profiles =
                ProfileManager::import_shell_profiles(&home).map_err(|e| (1u8, e.to_string()))?;
            println!(
                "Imported shell configuration. {} profiles are available. Original shell files were preserved.",
                profiles.len()
            );
            Ok(ExitCode::SUCCESS)
        }
        Command::ProfileAdd { name, directory } => {
            let home = home_dir().map_err(|m| (1u8, m))?;
            let profile = ProfileManager::add(&name, directory.as_deref(), &home)
                .map_err(|e| (1u8, e.to_string()))?;
            println!(
                "Added {}. Sign in with: claudock profile login {}",
                profile.name(),
                profile.name()
            );
            Ok(ExitCode::SUCCESS)
        }
        Command::ProfileAddApiKey { name, directory } => {
            let home = home_dir().map_err(|m| (1u8, m))?;
            let raw = read_secret_input("Console API key: ").map_err(|m| (1u8, m))?;
            let key = ConsoleAPIKey::parse(&raw).map_err(|e| (1u8, e.to_string()))?;
            let profile = ProfileManager::add_api_key(&name, &key, directory.as_deref(), &home)
                .map_err(|e| (1u8, e.to_string()))?;
            println!(
                "Added {} with its Console API key saved in Keychain. Start it with: claudock run {}",
                profile.name(),
                profile.name()
            );
            println!("The first interactive launch asks whether to use the API key; choose Yes.");
            Ok(ExitCode::SUCCESS)
        }
        Command::ProfileAddConsoleLogin { name, directory } => {
            let home = home_dir().map_err(|m| (1u8, m))?;
            let profile = ProfileManager::add_console_login(&name, directory.as_deref(), &home)
                .map_err(|e| (1u8, e.to_string()))?;
            println!(
                "Added {}. Sign in to its Anthropic Console account in your browser. If sign-in does not finish, sign in later with: claudock profile login {}",
                profile.name(),
                profile.name()
            );
            Ok(ExitCode::SUCCESS)
        }
        Command::ProfileAddVertex {
            name,
            vertex,
            directory,
        } => {
            let home = home_dir().map_err(|m| (1u8, m))?;
            let project = vertex.project.clone();
            let region = vertex.region.clone();
            let profile = ProfileManager::add_vertex(&name, vertex, directory.as_deref(), &home)
                .map_err(|e| (1u8, e.to_string()))?;
            println!(
                "Added {} for Google Cloud project {project}, region {region}. Authenticate with Google Application Default Credentials, then run: claudock run {}",
                profile.name(),
                profile.name()
            );
            println!(
                "Set a local estimated budget with: claudock profile set-credit {} AMOUNT",
                profile.name()
            );
            Ok(ExitCode::SUCCESS)
        }
        Command::ProfileAddEndpoint { name, endpoint } => {
            let home = home_dir().map_err(|m| (1u8, m))?;
            let raw = read_secret_input("Endpoint API key: ").map_err(|m| (1u8, m))?;
            let key = EndpointAPIKey::parse(&raw).map_err(|e| (1u8, e.to_string()))?;
            let host = endpoint.host();
            let model = endpoint.model.clone();
            let profile = ProfileManager::add_endpoint(&name, endpoint, &key, &home)
                .map_err(|e| (1u8, e.to_string()))?;
            println!(
                "Added {} for the third-party endpoint {host}, pinned to the model {model}, with its key saved in Keychain. Start it with: claudock run {}",
                profile.name(),
                profile.name()
            );
            println!(
                "Its first interactive launch asks whether you trust the folder. If Claude Code asks to make auto mode your default permission mode, choose No: the answer would change the settings every profile shares."
            );
            Ok(ExitCode::SUCCESS)
        }
        Command::ProfileAddCodex { name, directory } => {
            let home = home_dir().map_err(|m| (1u8, m))?;
            let profile = ProfileManager::add_codex(&name, directory.as_deref(), &home)
                .map_err(|e| (1u8, e.to_string()))?;
            println!(
                "Added {} with its own CODEX_HOME directory: {}",
                profile.name(),
                field(&profile.config_directory)
            );
            Ok(ExitCode::SUCCESS)
        }
        Command::ProfileRename { selector, new_name } => {
            let home = home_dir().map_err(|m| (1u8, m))?;
            let profile = resolve_profile(&selector, &home)?;
            let renamed = ProfileManager::rename(&profile, &new_name, &home)
                .map_err(|e| (1u8, e.to_string()))?;
            println!(
                "Renamed to {}. Claude data and login were preserved.",
                renamed.name()
            );
            Ok(ExitCode::SUCCESS)
        }
        Command::ProfileRemove { selector } => {
            let home = home_dir().map_err(|m| (1u8, m))?;
            let profile = resolve_profile(&selector, &home)?;
            ProfileManager::remove(&profile, &home).map_err(|e| (1u8, e.to_string()))?;
            match profile.auth_kind {
                ProfileAuthKind::ApiKey => println!(
                    "Removed {selector} from Claudock. Claude data, its Console API key, and your own shell commands were preserved."
                ),
                ProfileAuthKind::ConsoleLogin => println!(
                    "Removed {selector} from Claudock. Claude data, its Console sign-in, and your own shell commands were preserved."
                ),
                ProfileAuthKind::Subscription => println!(
                    "Removed {selector} from Claudock. Claude data, credentials, and your own shell commands were preserved."
                ),
                ProfileAuthKind::Endpoint => println!(
                    "Removed {selector} from Claudock. Claude data, its endpoint key, and your own shell commands were preserved."
                ),
                ProfileAuthKind::Vertex => println!(
                    "Removed {selector} from Claudock. Claude data and Google credentials were preserved."
                ),
                ProfileAuthKind::Codex => println!(
                    "Removed {selector} from Claudock. Profile data, credentials, and your own shell commands were preserved."
                ),
            }
            print_leftovers(&profile, &home);
            Ok(ExitCode::SUCCESS)
        }
        Command::ProfileSetKey { selector } => {
            let home = home_dir().map_err(|m| (1u8, m))?;
            let profile = resolve_profile(&selector, &home)?;
            if profile.auth_kind.is_endpoint() {
                let raw = read_secret_input("Endpoint API key: ").map_err(|m| (1u8, m))?;
                let key = EndpointAPIKey::parse(&raw).map_err(|e| (1u8, e.to_string()))?;
                EndpointKeyStore::save(&key, &profile, &home).map_err(|e| (1u8, e.to_string()))?;
                println!(
                    "Saved a new endpoint key for {} in Keychain.",
                    profile.name()
                );
                return Ok(ExitCode::SUCCESS);
            }
            if !profile.auth_kind.is_console() {
                return Err((
                    1u8,
                    format!(
                        "'{}' is a Claude subscription profile. Only profiles added with 'claudock profile add NAME --api-key', '--console', or '--endpoint URL --model MODEL' use a key.",
                        profile.name()
                    ),
                ));
            }
            let raw = read_secret_input("Console API key: ").map_err(|m| (1u8, m))?;
            let key = ConsoleAPIKey::parse(&raw).map_err(|e| (1u8, e.to_string()))?;
            if profile.auth_kind == ProfileAuthKind::ApiKey {
                APIKeyStore::save(&key, &profile, &home).map_err(|e| (1u8, e.to_string()))?;
                println!(
                    "Saved a new Console API key for {} in Keychain.",
                    profile.name()
                );
            } else {
                let switched = ProfileManager::set_auth_kind(
                    ProfileAuthKind::ApiKey,
                    &profile,
                    &home,
                    |switched| {
                        APIKeyStore::save(&key, switched, &home)?;
                        Ok(())
                    },
                )
                .map_err(|e| (1u8, e.to_string()))?;
                let service = shell_quote(&ConsoleLogin::keychain_service(&switched));
                println!(
                    "Saved a Console API key for {} in Keychain; {} now uses it instead of its Console account sign-in.",
                    switched.name(),
                    switched.name()
                );
                println!(
                    "Claude Code's key from that sign-in stays in Keychain, unused, under service {service}. To delete it: security delete-generic-password -s {service}"
                );
                println!(
                    "To switch back, sign in again with: claudock profile login {} --console",
                    switched.name()
                );
            }
            Ok(ExitCode::SUCCESS)
        }
        Command::ProfileSetEndpoint {
            selector,
            url,
            model,
            behaves_as,
        } => {
            let home = home_dir().map_err(|m| (1u8, m))?;
            let profile = resolve_profile(&selector, &home)?;
            let Some(current) = profile
                .endpoint
                .as_ref()
                .filter(|_| profile.auth_kind.is_endpoint())
            else {
                return Err((
                    1u8,
                    format!(
                        "'{}' is not a third-party endpoint profile. Add one with: claudock profile add NAME --endpoint URL --model MODEL",
                        profile.name()
                    ),
                ));
            };
            if url.is_none() && model.is_none() && behaves_as.is_none() {
                let suffix = current
                    .behaves_as
                    .as_deref()
                    .map(|b| format!(", which behaves as {b}."))
                    .unwrap_or_else(|| ".".to_owned());
                println!(
                    "{} uses the third-party endpoint {} with the model {}{suffix}",
                    profile.name(),
                    current.base_url,
                    current.model
                );
                println!(
                    "Change them with: claudock profile set-endpoint {} [--endpoint URL] [--model MODEL] [--behaves-as CATALOG_MODEL|none]",
                    profile.name()
                );
                return Ok(ExitCode::SUCCESS);
            }
            let next_behaves = match behaves_as {
                Some(explicit) => explicit,
                None => current.behaves_as.clone(),
            };
            let next_ep = EndpointConfiguration::new(
                url.as_deref().unwrap_or(&current.base_url),
                model.as_deref().unwrap_or(&current.model),
                next_behaves.as_deref(),
            )
            .map_err(|e| (1u8, e.to_string()))?;
            let changed = ProfileManager::set_endpoint(next_ep, &profile, &home)
                .map_err(|e| (1u8, e.to_string()))?;
            let ep = changed.endpoint.as_ref().unwrap();
            let suffix = ep
                .behaves_as
                .as_deref()
                .map(|b| format!(", which behaves as {b}"))
                .unwrap_or_default();
            println!(
                "{} now uses {} with the model {}{suffix}. Its key was kept.",
                changed.name(),
                ep.base_url,
                ep.model
            );
            Ok(ExitCode::SUCCESS)
        }
        Command::ProfileSetCredit { selector, amount } => {
            let home = home_dir().map_err(|m| (1u8, m))?;
            let profile = resolve_profile(&selector, &home)?;
            if !profile.auth_kind.tracks_credit() {
                let err = if profile.auth_kind.is_endpoint() {
                    APICreditError::EndpointProfile(profile.name())
                } else {
                    APICreditError::SubscriptionProfile(profile.name())
                };
                return Err((1u8, err.to_string()));
            }
            let credit = APICreditStore::set_balance(amount, &profile, &home, Utc::now())
                .map_err(|e| (1u8, e.to_string()))?;
            if profile.auth_kind == ProfileAuthKind::Vertex {
                println!(
                    "Set {}'s local Vertex budget to {}. This estimate counts reported costs from Claudock sessions on this Mac; it does not enforce a Google Cloud quota or spending cap.",
                    profile.name(),
                    credit.balance_text()
                );
            } else {
                println!(
                    "Set {}'s Console credit to {} as of {}. 'claudock usage' shows what is left after the Claude Code sessions Claudock starts on this Mac; set it again from the Console balance any time.",
                    profile.name(),
                    credit.balance_text(),
                    credit.as_of.to_rfc3339_opts(SecondsFormat::Secs, true)
                );
            }
            Ok(ExitCode::SUCCESS)
        }
        Command::ProfileSetToken { selector, expires } => {
            let home = home_dir().map_err(|m| (1u8, m))?;
            let profile = resolve_token_profile(&selector, &home)?;
            let raw = read_secret_input("Inference token: ").map_err(|m| (1u8, m))?;
            let token = MintTokenStore::import_token(&raw, &profile, expires, &home)
                .map_err(|e| (1u8, e.to_string()))?;
            let exp_text = token
                .expires_at
                .map(|dt| dt.to_rfc3339_opts(SecondsFormat::Secs, true))
                .unwrap_or_else(|| "unknown".to_owned());
            println!(
                "Saved an inference token for {} in Keychain; 'claudock run {}' uses it. Expires: {exp_text}. Its account is not verified.",
                profile.name(),
                profile.name()
            );
            Ok(ExitCode::SUCCESS)
        }
        Command::ProfileClearToken { selector } => {
            let home = home_dir().map_err(|m| (1u8, m))?;
            let profile = resolve_token_profile(&selector, &home)?;
            let deleted =
                MintTokenStore::delete(&profile, &home).map_err(|e| (1u8, e.to_string()))?;
            if !deleted {
                return Err((
                    1u8,
                    format!("No inference token is saved for '{}'.", profile.name()),
                ));
            }
            println!(
                "Deleted the inference token saved for {} from Keychain (service {}). Claude Code's own login was not touched.",
                profile.name(),
                MintTokenStore::service_name(&profile)
            );
            let required = InferenceTokenPolicy::is_required(&home).unwrap_or(false);
            if required {
                println!(
                    "Claudock requires an inference token to launch, so 'claudock run {}' is refused until you save one: claudock profile setup-token {}, then pbpaste | claudock profile set-token {}.",
                    profile.name(),
                    profile.name(),
                    profile.name()
                );
            } else {
                println!(
                    "'claudock run {}' now starts Claude with the profile's normal login.",
                    profile.name()
                );
            }
            Ok(ExitCode::SUCCESS)
        }
        Command::ProfileSetupToken { selector } => {
            let home = home_dir().map_err(|m| (1u8, m))?;
            let profile = resolve_token_profile(&selector, &home)?;
            let notice = format!(
                "Sign the browser in to the claude.ai account for {} first. When the token is shown, save it with: pbpaste | claudock profile set-token {}",
                profile.name(),
                profile.name()
            );
            launch_profile(
                &profile,
                &["setup-token".to_owned()],
                true,
                Some(&notice),
                false,
                &home,
            )
        }
        Command::ProfileTokens => {
            let home = home_dir().map_err(|m| (1u8, m))?;
            let profiles = ProfileStore::load(&home).map_err(|e| (1u8, e.to_string()))?;
            let now = Utc::now();
            let mut out = io::stdout().lock();
            let _ = writeln!(out, "PROFILE\tTOKEN_STATUS\tEXPIRES_UTC");
            for profile in &profiles {
                let (status, expires) = MintTokenStore::cli_status(profile, &home, now);
                let line = [field(&profile.name()), field(status), field(&expires)].join("\t");
                let _ = writeln!(out, "{line}");
            }
            drop(out);
            let required = InferenceTokenPolicy::is_required(&home).unwrap_or(false);
            let mut err = io::stderr().lock();
            let _ = writeln!(
                err,
                "require-token: {}",
                if required { "on" } else { "off" }
            );
            Ok(ExitCode::SUCCESS)
        }
        Command::ProfileLogin { selector, console } => {
            let home = home_dir().map_err(|m| (1u8, m))?;
            let profile = resolve_profile(&selector, &home)?;
            match profile.auth_kind {
                ProfileAuthKind::Subscription => {
                    if console {
                        return Err((
                            1u8,
                            format!(
                                "'{}' is a Claude subscription profile and signs in with: claudock profile login {}. For an Anthropic Console account, add a profile with: claudock profile add NAME --console",
                                profile.name(),
                                profile.name()
                            ),
                        ));
                    }
                    let args: Vec<String> = CLAUDE_AI_SIGN_IN_ARGS
                        .iter()
                        .map(|s| (*s).to_owned())
                        .collect();
                    launch_profile(&profile, &args, true, None, false, &home)
                }
                ProfileAuthKind::ConsoleLogin => {
                    let args: Vec<String> = CONSOLE_SIGN_IN_ARGS
                        .iter()
                        .map(|s| (*s).to_owned())
                        .collect();
                    launch_profile(&profile, &args, true, None, false, &home)
                }
                ProfileAuthKind::ApiKey => {
                    if !console {
                        return Err((1u8, api_key_sign_in_message(&profile.name())));
                    }
                    switch_to_console_sign_in(&profile, &home)
                }
                ProfileAuthKind::Endpoint => Err((1u8, endpoint_sign_in_message(&profile.name()))),
                ProfileAuthKind::Vertex => Err((
                    2u8,
                    "Vertex uses Google Application Default Credentials; run gcloud auth application-default login separately. Run 'claudock help' for usage."
                        .to_owned(),
                )),
                ProfileAuthKind::Codex => Err((
                    2u8,
                    "Codex profiles manage their own sign-in. Run 'claudock help' for usage."
                        .to_owned(),
                )),
            }
        }
        Command::ProfileSwap { options } => {
            let home = home_dir().map_err(|m| (1u8, m))?;
            let inherited = LaunchCommand::inherited_env();
            let plan = plan_swap(&options, &home, &inherited, Utc::now(), write_error)
                .map_err(|e| (e.exit_code(), e.to_string()))?;
            write_error(&plan.notice());
            if plan.dry_run {
                let exe = current_executable().map_err(|m| (1u8, m))?;
                println!("{}", plan.dry_run_json(&exe));
                return Ok(ExitCode::SUCCESS);
            }
            env::set_current_dir(&plan.cwd).map_err(|_| {
                (
                    1u8,
                    "cannot enter the profile swap working directory".to_owned(),
                )
            })?;
            launch_profile(&plan.target, &plan.vendor_args, false, None, false, &home)
        }
        Command::ProfileSync {
            dry_run,
            json,
            no_mcp_oauth,
        } => {
            let home = home_dir().map_err(|m| (1u8, m))?;
            let options = SharedWorkspaceSyncOptions {
                dry_run,
                sync_mcp_oauth: !no_mcp_oauth,
                backup_dir: None,
            };
            let report = SharedProfileWorkspace::sync_all(&home, &options)
                .map_err(|e| (1u8, e.to_string()))?;
            if json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&report).unwrap_or_else(|_| "{}".to_owned())
                );
            } else {
                let verb = if dry_run {
                    "Dry run: would sync"
                } else {
                    "Synced"
                };
                println!(
                    "{verb} {} Claude profile(s): {} link(s) created, {} entry/entries merged, {} .claude.json updated, {} MCP OAuth store(s) updated, {} backup(s) created.",
                    report.profiles_scanned,
                    report.links_created,
                    report.entries_merged,
                    report.claude_json_updated,
                    report.mcp_oauth_updated,
                    report.backups_created,
                );
                if let Some(ref backup_dir) = report.backup_directory {
                    println!("Backups saved in: {}", field(backup_dir));
                }
                if !report.mcp_oauth_servers.is_empty() {
                    let servers: Vec<String> =
                        report.mcp_oauth_servers.iter().map(|s| field(s)).collect();
                    println!("Shared MCP OAuth servers: {}", servers.join(", "));
                }
                for warning in &report.warnings {
                    write_error(warning);
                }
            }
            Ok(ExitCode::SUCCESS)
        }
        Command::Run {
            selector,
            claude_args,
            allow_cross_provider_resume,
        } => {
            let home = home_dir().map_err(|m| (1u8, m))?;
            let profile = resolve_profile(&selector, &home)?;
            launch_profile(
                &profile,
                &claude_args,
                false,
                None,
                allow_cross_provider_resume,
                &home,
            )
        }
        Command::BoundLaunch {
            profile_id,
            service_name,
            login,
            claude_args,
        } => {
            let home = home_dir().map_err(|m| (1u8, m))?;
            let profiles = ProfileStore::load(&home).map_err(|e| (1u8, e.to_string()))?;
            let matches: Vec<&Profile> = profiles.iter().filter(|p| p.id() == profile_id).collect();
            let Some(profile) = (matches.len() == 1)
                .then(|| matches[0])
                .filter(|p| CredentialStore::service_name(p) == service_name)
            else {
                return Err((
                    2u8,
                    "The selected profile changed. Choose it again in Claudock. Run 'claudock help' for usage."
                        .to_owned(),
                ));
            };
            if login {
                match profile.auth_kind {
                    ProfileAuthKind::ApiKey => {
                        return Err((1u8, api_key_sign_in_message(&profile.name())));
                    }
                    ProfileAuthKind::Endpoint => {
                        return Err((1u8, endpoint_sign_in_message(&profile.name())));
                    }
                    ProfileAuthKind::Vertex => {
                        return Err((
                            2u8,
                            "Vertex uses Google Application Default Credentials. Run 'claudock help' for usage."
                                .to_owned(),
                        ));
                    }
                    ProfileAuthKind::Codex => {
                        return Err((
                            2u8,
                            "Codex profiles manage their own sign-in. Run 'claudock help' for usage."
                                .to_owned(),
                        ));
                    }
                    ProfileAuthKind::ConsoleLogin => {
                        let args: Vec<String> = CONSOLE_SIGN_IN_ARGS
                            .iter()
                            .map(|s| (*s).to_owned())
                            .collect();
                        return launch_profile(profile, &args, true, None, false, &home);
                    }
                    ProfileAuthKind::Subscription => {
                        let args: Vec<String> = CLAUDE_AI_SIGN_IN_ARGS
                            .iter()
                            .map(|s| (*s).to_owned())
                            .collect();
                        return launch_profile(profile, &args, true, None, false, &home);
                    }
                }
            }
            launch_profile(profile, &claude_args, false, None, false, &home)
        }
        Command::ShellEnable => {
            let home = home_dir().map_err(|m| (1u8, m))?;
            let exe = current_executable().map_err(|m| (1u8, m))?;
            ShellIntegration::enable(&exe, &home).map_err(|e| (1u8, e.to_string()))?;
            println!(
                "Claudock shell integration enabled. Open a new Terminal tab to use 'claudock' and managed 'claude-NAME' shortcuts."
            );
            Ok(ExitCode::SUCCESS)
        }
        Command::ShellDisable => {
            let home = home_dir().map_err(|m| (1u8, m))?;
            ShellIntegration::disable(&home).map_err(|e| (1u8, e.to_string()))?;
            println!("Claudock shell integration disabled. Open a new Terminal tab to unload it.");
            Ok(ExitCode::SUCCESS)
        }
        Command::ShellStatus => {
            let home = home_dir().map_err(|m| (1u8, m))?;
            let enabled = ShellIntegration::status(&home).map_err(|e| (1u8, e.to_string()))?;
            println!("{}", if enabled { "enabled" } else { "disabled" });
            Ok(ExitCode::SUCCESS)
        }
        Command::ShellProfileNames => {
            let home = home_dir().map_err(|m| (1u8, m))?;
            let names = ShellIntegration::profile_names(&home).map_err(|e| (1u8, e.to_string()))?;
            let mut out = io::stdout().lock();
            let _ = writeln!(out, "claudock-profile-names-v1");
            for name in names {
                let _ = writeln!(out, "{name}");
            }
            Ok(ExitCode::SUCCESS)
        }
        Command::RequireToken(Some(required)) => {
            let home = home_dir().map_err(|m| (1u8, m))?;
            InferenceTokenPolicy::set_required(required, &home)
                .map_err(|e| (1u8, e.to_string()))?;
            if required {
                println!(
                    "Claudock now requires an inference token to launch subscription profiles; it no longer falls back to their normal login."
                );
            } else {
                println!(
                    "Claudock no longer requires an inference token; subscription profiles without one launch with their normal login."
                );
            }
            Ok(ExitCode::SUCCESS)
        }
        Command::RequireToken(None) => {
            let home = home_dir().map_err(|m| (1u8, m))?;
            let required =
                InferenceTokenPolicy::is_required(&home).map_err(|e| (1u8, e.to_string()))?;
            println!("{}", if required { "on" } else { "off" });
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

// ---------------------------------------------------------------------------
// Argument Parsing (strict validation, never echoes credentials)
// ---------------------------------------------------------------------------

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
        "auto" => Ok(Command::RemovedAuto),
        "run" => parse_run_args(&args[1..]),
        "launch-bound" => parse_bound_launch_args(&args[1..]),
        "usage" => parse_usage_args(&args[1..]),
        "available" => parse_available_args(&args[1..]),
        "require-token" => {
            if args.len() == 2 {
                match args[1].as_str() {
                    "on" => Ok(Command::RequireToken(Some(true))),
                    "off" => Ok(Command::RequireToken(Some(false))),
                    "status" => Ok(Command::RequireToken(None)),
                    _ => Err("Unknown command or unexpected arguments.".to_owned()),
                }
            } else {
                Err("Unknown command or unexpected arguments.".to_owned())
            }
        }
        "shell" => {
            if args.len() == 2 {
                match args[1].as_str() {
                    "enable" => Ok(Command::ShellEnable),
                    "disable" => Ok(Command::ShellDisable),
                    "status" => Ok(Command::ShellStatus),
                    "profile-names" => Ok(Command::ShellProfileNames),
                    _ => Err("Unknown command or unexpected arguments.".to_owned()),
                }
            } else {
                Err("Unknown command or unexpected arguments.".to_owned())
            }
        }
        "profile" => parse_profile_args(&args[1..]),
        _ => Err("Unknown command or unexpected arguments.".to_owned()),
    }
}

fn parse_profile_args(args: &[String]) -> Result<Command, String> {
    let Some(sub) = args.first().map(String::as_str) else {
        return Err("Unknown command or unexpected arguments.".to_owned());
    };
    match sub {
        "list" if args.len() == 1 => Ok(Command::ProfileList),
        "import-shell" if args.len() == 1 => Ok(Command::ProfileImportShell),
        "tokens" if args.len() == 1 => Ok(Command::ProfileTokens),
        "add" if args.len() >= 2 => parse_profile_add(&args[1], &args[2..]),
        "rename" if args.len() == 3 => Ok(Command::ProfileRename {
            selector: parse_selector(&args[1])?,
            new_name: parse_new_name(&args[2])?,
        }),
        "remove" if args.len() == 2 => Ok(Command::ProfileRemove {
            selector: parse_selector(&args[1])?,
        }),
        "set-key" if args.len() == 2 => Ok(Command::ProfileSetKey {
            selector: parse_selector(&args[1])?,
        }),
        "set-key" if args.len() > 2 => Err(
            "The key is read from standard input, never from arguments.".to_owned(),
        ),
        "set-endpoint" if args.len() >= 2 => parse_set_endpoint(&args[1], &args[2..]),
        "set-credit" if args.len() == 3 => Ok(Command::ProfileSetCredit {
            selector: parse_selector(&args[1])?,
            amount: APICreditAmount::parse(&args[2]).map_err(|e| e.to_string())?,
        }),
        "set-credit" if args.len() != 3 => Err(
            "profile set-credit takes a profile name and an amount in US dollars: claudock profile set-credit NAME AMOUNT."
                .to_owned(),
        ),
        "set-token" if args.len() == 2 => Ok(Command::ProfileSetToken {
            selector: parse_selector(&args[1])?,
            expires: None,
        }),
        "set-token" if args.len() == 4 && args[2] == "--expires" => Ok(Command::ProfileSetToken {
            selector: parse_selector(&args[1])?,
            expires: Some(parse_expiry(&args[3])?),
        }),
        "set-token" if args.len() > 2 => Err(
            "The token is read from standard input, never from arguments: claudock profile set-token NAME [--expires ISO8601_DATE]."
                .to_owned(),
        ),
        "clear-token" if args.len() == 2 => Ok(Command::ProfileClearToken {
            selector: parse_selector(&args[1])?,
        }),
        "clear-token" if args.len() > 2 => Err(
            "profile clear-token takes only a profile name: claudock profile clear-token NAME."
                .to_owned(),
        ),
        "setup-token" if args.len() == 2 => Ok(Command::ProfileSetupToken {
            selector: parse_selector(&args[1])?,
        }),
        "setup-token" if args.len() > 2 => Err(
            "profile setup-token takes only a profile name: claudock profile setup-token NAME."
                .to_owned(),
        ),
        "login" if args.len() == 2 => Ok(Command::ProfileLogin {
            selector: parse_selector(&args[1])?,
            console: false,
        }),
        "login" if args.len() == 3 && args[2] == "--console" => Ok(Command::ProfileLogin {
            selector: parse_selector(&args[1])?,
            console: true,
        }),
        "swap" => {
            let options = parse_swap_args(&args[1..]).map_err(|e| e.to_string())?;
            Ok(Command::ProfileSwap { options })
        }
        "sync" => parse_profile_sync(&args[1..]),
        _ => Err("Unknown command or unexpected arguments.".to_owned()),
    }
}

fn parse_profile_sync(options: &[String]) -> Result<Command, String> {
    let mut dry_run = false;
    let mut json = false;
    let mut no_mcp_oauth = false;
    for opt in options {
        match opt.as_str() {
            "--dry-run" if !dry_run => dry_run = true,
            "--json" if !json => json = true,
            "--no-mcp-oauth" if !no_mcp_oauth => no_mcp_oauth = true,
            _ => {
                return Err(
                    "Use: claudock profile sync [--dry-run] [--json] [--no-mcp-oauth].".to_owned(),
                );
            }
        }
    }
    Ok(Command::ProfileSync {
        dry_run,
        json,
        no_mcp_oauth,
    })
}

fn parse_profile_add(name_raw: &str, options: &[String]) -> Result<Command, String> {
    let name = parse_new_name(name_raw)?;
    let mut kinds: Vec<&str> = Vec::new();
    let mut directory: Option<String> = None;
    let mut endpoint: Option<String> = None;
    let mut model: Option<String> = None;
    let mut behaves_as: Option<String> = None;
    let mut project: Option<String> = None;
    let mut region: Option<String> = None;
    let mut adc: Option<String> = None;

    let mut i = 0usize;
    while i < options.len() {
        let opt = options[i].as_str();
        if matches!(
            opt,
            "--api-key" | "--console" | "--endpoint" | "--vertex" | "--codex"
        ) && !kinds.is_empty()
            && !kinds.contains(&opt)
        {
            return Err(
                "Choose only one of --api-key, --console, --endpoint, --vertex, or --codex."
                    .to_owned(),
            );
        }
        match opt {
            "--api-key" | "--console" | "--vertex" | "--codex" if !kinds.contains(&opt) => {
                kinds.push(opt);
                i += 1;
            }
            "--endpoint" | "--model" | "--behaves-as" if i + 1 >= options.len() => {
                return Err(format!(
                    "{opt} needs a value: claudock profile add NAME --endpoint URL --model MODEL [--behaves-as CATALOG_MODEL]."
                ));
            }
            "--behaves-as" if behaves_as.is_none() => {
                behaves_as = Some(
                    EndpointConfiguration::validated_behaves_as(&options[i + 1])
                        .map_err(|e| e.to_string())?,
                );
                i += 2;
            }
            "--endpoint" if endpoint.is_none() => {
                endpoint = Some(
                    EndpointConfiguration::validated_base_url(&options[i + 1])
                        .map_err(|e| e.to_string())?,
                );
                kinds.push("--endpoint");
                i += 2;
            }
            "--model" if model.is_none() => {
                model = Some(
                    EndpointConfiguration::validated_model(&options[i + 1])
                        .map_err(|e| e.to_string())?,
                );
                i += 2;
            }
            "--project" if project.is_none() && i + 1 < options.len() => {
                project = Some(options[i + 1].clone());
                i += 2;
            }
            "--region" if region.is_none() && i + 1 < options.len() => {
                region = Some(options[i + 1].clone());
                i += 2;
            }
            "--adc" if adc.is_none() && i + 1 < options.len() => {
                adc = Some(options[i + 1].clone());
                i += 2;
            }
            "--directory" if directory.is_none() && i + 1 < options.len() => {
                let path = &options[i + 1];
                if !path.starts_with('/')
                    || path.bytes().any(|b| b == 0 || b == b'\n' || b == b'\r')
                {
                    return Err("--directory requires an absolute directory path.".to_owned());
                }
                directory = Some(path.clone());
                i += 2;
            }
            other
                if other.starts_with("--api-key=")
                    || (kinds.contains(&"--api-key") && !other.starts_with('-')) =>
            {
                return Err(
                    "--api-key takes no value. The key is read from standard input, never from arguments."
                        .to_owned(),
                );
            }
            _ => return Err("Unknown command or unexpected arguments.".to_owned()),
        }
    }

    if kinds.as_slice() == ["--vertex"] {
        let (Some(proj), Some(reg)) = (project, region) else {
            return Err(
                "Use: claudock profile add NAME --vertex --project PROJECT_ID --region REGION [--directory ABS_PATH]."
                    .to_owned(),
            );
        };
        if model.is_some() || behaves_as.is_some() {
            return Err(
                "Use: claudock profile add NAME --vertex --project PROJECT_ID --region REGION [--directory ABS_PATH]."
                    .to_owned(),
            );
        }
        let vertex = VertexConfiguration::new(proj, reg, adc).map_err(|e| e.to_string())?;
        return Ok(Command::ProfileAddVertex {
            name,
            vertex,
            directory,
        });
    }
    if project.is_some() || region.is_some() || adc.is_some() {
        return Err("--project and --region require --vertex.".to_owned());
    }
    if let Some(base_url) = endpoint {
        let Some(model) = model else {
            return Err(
                "--endpoint needs --model MODEL, the one model the profile is pinned to."
                    .to_owned(),
            );
        };
        if directory.is_some() {
            return Err(
                "An endpoint profile gets a config folder of its own; --directory does not combine with --endpoint."
                    .to_owned(),
            );
        }
        let ep = EndpointConfiguration::new(&base_url, &model, behaves_as.as_deref())
            .map_err(|e| e.to_string())?;
        return Ok(Command::ProfileAddEndpoint { name, endpoint: ep });
    }
    if model.is_some() || behaves_as.is_some() {
        return Err(
            "--model and --behaves-as go with --endpoint URL: claudock profile add NAME --endpoint URL --model MODEL."
                .to_owned(),
        );
    }
    match kinds.as_slice() {
        ["--api-key"] => Ok(Command::ProfileAddApiKey { name, directory }),
        ["--console"] => Ok(Command::ProfileAddConsoleLogin { name, directory }),
        ["--codex"] => Ok(Command::ProfileAddCodex { name, directory }),
        [] => Ok(Command::ProfileAdd { name, directory }),
        _ => Err("Unknown command or unexpected arguments.".to_owned()),
    }
}

fn parse_set_endpoint(selector_raw: &str, options: &[String]) -> Result<Command, String> {
    let selector = parse_selector(selector_raw)?;
    let mut url: Option<String> = None;
    let mut model: Option<String> = None;
    let mut behaves_as: Option<Option<String>> = None;
    let mut i = 0usize;
    while i < options.len() {
        let opt = options[i].as_str();
        let valid_pair = i + 1 < options.len()
            && ((opt == "--endpoint" && url.is_none())
                || (opt == "--model" && model.is_none())
                || (opt == "--behaves-as" && behaves_as.is_none()));
        if !valid_pair {
            return Err(
                "Use: claudock profile set-endpoint NAME [--endpoint URL] [--model MODEL] [--behaves-as CATALOG_MODEL|none]."
                    .to_owned(),
            );
        }
        let val = &options[i + 1];
        match opt {
            "--endpoint" => {
                url = Some(
                    EndpointConfiguration::validated_base_url(val).map_err(|e| e.to_string())?,
                );
            }
            "--model" => {
                model =
                    Some(EndpointConfiguration::validated_model(val).map_err(|e| e.to_string())?);
            }
            _ => {
                if val == "none" {
                    behaves_as = Some(None);
                } else {
                    behaves_as = Some(Some(
                        EndpointConfiguration::validated_behaves_as(val)
                            .map_err(|e| e.to_string())?,
                    ));
                }
            }
        }
        i += 2;
    }
    Ok(Command::ProfileSetEndpoint {
        selector,
        url,
        model,
        behaves_as,
    })
}

fn parse_expiry(raw: &str) -> Result<DateTime<Utc>, String> {
    if let Ok(dt) = DateTime::parse_from_rfc3339(raw) {
        let utc = dt.with_timezone(&Utc);
        if utc.timestamp() > 0 || (utc.timestamp() == 0 && utc.timestamp_subsec_nanos() > 0) {
            return Ok(utc);
        }
    }
    if let Ok(date) = NaiveDate::parse_from_str(raw, "%Y-%m-%d")
        && let Some(ndt) = date.and_hms_opt(0, 0, 0)
    {
        let utc = DateTime::<Utc>::from_naive_utc_and_offset(ndt, Utc);
        if utc.timestamp() > 0 {
            return Ok(utc);
        }
    }
    Err("--expires needs an ISO 8601 date, such as 2026-12-31 or 2026-12-31T23:59:59Z.".to_owned())
}

fn reject_credential_arg(value: &str) -> Result<(), String> {
    if value.to_ascii_lowercase().starts_with("sk-ant-") {
        return Err(
            "That looks like a Claude key or token, not a profile name. Keys and tokens are read from standard input, never from arguments."
                .to_owned(),
        );
    }
    Ok(())
}

fn parse_selector(value: &str) -> Result<String, String> {
    reject_credential_arg(value)?;
    if value.is_empty()
        || !value
            .chars()
            .all(|c| c.is_alphanumeric() || c == '_' || c == '-')
    {
        return Err("Use a profile name or its exact claude-NAME selector.".to_owned());
    }
    Ok(value.to_owned())
}

fn parse_new_name(value: &str) -> Result<String, String> {
    reject_credential_arg(value)?;
    if value.eq_ignore_ascii_case("default") || value.eq_ignore_ascii_case("auto") {
        return Err(
            "The profile names 'default' and 'auto' are reserved. Choose another name.".to_owned(),
        );
    }
    let valid = (1..=40).contains(&value.len())
        && value
            .bytes()
            .next()
            .is_some_and(|b| b.is_ascii_alphanumeric())
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-');
    if !valid {
        return Err(
            "Use 1–40 letters, numbers, underscores, or hyphens, starting with a letter or number."
                .to_owned(),
        );
    }
    Ok(value.to_owned())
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

// ---------------------------------------------------------------------------
// Helpers & Secret Input (hidden TTY / bounded piped stdin, never argv)
// ---------------------------------------------------------------------------

fn resolve_profile(selector: &str, home: &Path) -> Result<Profile, (u8, String)> {
    match ProfileStore::resolve(selector, home) {
        Ok(Some(profile)) => Ok(profile),
        Ok(None) => Err((
            1u8,
            format!("No profile named '{selector}'. Run 'claudock profile list'."),
        )),
        Err(err) => Err((1u8, err.to_string())),
    }
}

fn resolve_token_profile(selector: &str, home: &Path) -> Result<Profile, (u8, String)> {
    let profile = resolve_profile(selector, home)?;
    match profile.auth_kind {
        ProfileAuthKind::Subscription => {}
        ProfileAuthKind::ApiKey => {
            return Err((
                1u8,
                format!(
                    "'{}' uses a Console API key. Inference tokens are only for Claude subscription profiles.",
                    profile.name()
                ),
            ));
        }
        ProfileAuthKind::ConsoleLogin => {
            return Err((
                1u8,
                format!(
                    "'{}' signs in to an Anthropic Console account. Inference tokens are only for Claude subscription profiles.",
                    profile.name()
                ),
            ));
        }
        ProfileAuthKind::Endpoint => {
            return Err((
                1u8,
                format!(
                    "'{}' uses a third-party endpoint with its own key. Inference tokens are only for Claude subscription profiles.",
                    profile.name()
                ),
            ));
        }
        ProfileAuthKind::Vertex => {
            return Err((
                2u8,
                "Vertex uses Google Application Default Credentials, not an inference token. Run 'claudock help' for usage."
                    .to_owned(),
            ));
        }
        ProfileAuthKind::Codex => {
            return Err((
                1u8,
                "Inference tokens are only for Claude subscription profiles.".to_owned(),
            ));
        }
    }
    if profile.discovery_note.is_some() || profile.is_vertex || profile.config_directory.is_empty()
    {
        return Err((
            1u8,
            "Choose a supported Claude subscription profile.".to_owned(),
        ));
    }
    Ok(profile)
}

fn print_leftovers(profile: &Profile, home: &Path) {
    let lookup = ProfileKeychainItems::lookup(profile, home);
    if !lookup.existing.is_empty() || !lookup.unchecked.is_empty() {
        println!("Credentials left in Keychain. To delete one, run its command:");
        for item in &lookup.existing {
            println!("  {}\n    {}", item.title(), item.delete_command());
        }
        for item in &lookup.unchecked {
            println!(
                "  {} (Keychain could not be checked; it may not exist)\n    {}",
                item.title(),
                item.delete_command()
            );
        }
    }
    if !profile.config_directory.is_empty() {
        let shown = field(&profile.config_directory);
        let note = if shown == profile.config_directory {
            ""
        } else {
            " (control characters in the name are shown as spaces)"
        };
        println!("Config folder: {}{note}", shell_quote(&shown));
    }
    if profile.auth_kind.is_endpoint() {
        println!(
            "Keys and tokens stay valid until they are revoked: an endpoint key at its provider, others in the Console or on claude.ai."
        );
    } else {
        println!(
            "Keys and tokens stay valid at Anthropic until they are revoked in the Console or on claude.ai."
        );
    }
}

fn read_secret_input(prompt: &str) -> Result<String, String> {
    let is_tty = unsafe { libc::isatty(libc::STDIN_FILENO) == 1 };
    let data = if is_tty {
        read_terminal_secret(prompt)?
    } else {
        read_piped_secret()?
    };
    String::from_utf8(data).map_err(|_| "Standard input is not UTF-8 text.".to_owned())
}

fn read_piped_secret() -> Result<Vec<u8>, String> {
    let mut data = Vec::new();
    let stdin = io::stdin();
    let mut handle = stdin.lock().take((SECRET_INPUT_LIMIT + 1) as u64);
    handle
        .read_to_end(&mut data)
        .map_err(|_| "Could not read standard input.".to_owned())?;
    if data.len() > SECRET_INPUT_LIMIT {
        return Err("Standard input is larger than 4 KiB.".to_owned());
    }
    Ok(data)
}

fn read_terminal_secret(prompt: &str) -> Result<Vec<u8>, String> {
    let mut saved: libc::termios = unsafe { std::mem::zeroed() };
    if unsafe { libc::tcgetattr(libc::STDIN_FILENO, &mut saved) } != 0 {
        return Err("Could not read the terminal settings.".to_owned());
    }
    struct TermiosRestore(libc::termios);
    impl Drop for TermiosRestore {
        fn drop(&mut self) {
            unsafe {
                let _ = libc::tcsetattr(libc::STDIN_FILENO, libc::TCSAFLUSH, &self.0);
            }
        }
    }
    let _restore = TermiosRestore(saved);

    let mut hidden = saved;
    hidden.c_lflag &= !(libc::ECHO | libc::ECHONL);
    loop {
        if unsafe { libc::tcsetattr(libc::STDIN_FILENO, libc::TCSAFLUSH, &hidden) } == 0 {
            break;
        }
        if io::Error::last_os_error().raw_os_error() != Some(libc::EINTR) {
            return Err("Could not hide terminal input.".to_owned());
        }
    }

    {
        let mut stderr = io::stderr().lock();
        let _ = stderr.write_all(prompt.as_bytes());
        let _ = stderr.flush();
    }

    let mut data = Vec::new();
    loop {
        let mut byte = 0u8;
        let count = unsafe { libc::read(libc::STDIN_FILENO, (&mut byte as *mut u8).cast(), 1) };
        if count < 0 {
            if io::Error::last_os_error().raw_os_error() == Some(libc::EINTR) {
                continue;
            }
            return Err("Could not read the terminal.".to_owned());
        }
        if count == 0 || byte == b'\n' {
            break;
        }
        data.push(byte);
        if data.len() > SECRET_INPUT_LIMIT {
            return Err("The input is larger than 4 KiB.".to_owned());
        }
    }
    {
        let mut stderr = io::stderr().lock();
        let _ = stderr.write_all(b"\n");
        let _ = stderr.flush();
    }
    Ok(data)
}

fn current_executable() -> Result<String, String> {
    let exe = env::current_exe().map_err(|_| {
        "Could not locate this Claudock CLI executable. Enable shell integration from Claudock Settings."
            .to_owned()
    })?;
    let resolved = fs::canonicalize(&exe).unwrap_or(exe);
    Ok(resolved.to_string_lossy().into_owned())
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

fn subscription_reading(profile: &Profile, home: &Path) -> Result<UsageReading, MonitorError> {
    let creds = CredentialStore::read(profile, home)?;
    let snapshot = UsageClient::fetch(&creds)?;
    Ok(UsageReading::from_snapshot(
        creds.subscription_plan(),
        snapshot,
    ))
}

fn run_usage(home: &Path, max_age: Duration, as_json: bool) -> Result<ExitCode, (u8, String)> {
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
            match APICreditStore::status(profile, home) {
                Ok(Some(credit)) => {
                    let plan = if profile.auth_kind == ProfileAuthKind::Vertex {
                        "Vertex AI"
                    } else {
                        APICreditStatus::PLAN
                    };
                    if as_json {
                        json_rows.push(json!({
                            "profile": name,
                            "command": profile.command,
                            "status": "current",
                            "plan": plan,
                            "window": credit.usage_window(),
                            "usedPercent": credit.used_percent_text(),
                            "balanceUSD": credit.balance.to_string(),
                            "spentUSD": credit.spent.to_string(),
                            "leftUSD": credit.left().to_string(),
                            "asOf": credit.as_of.to_rfc3339_opts(SecondsFormat::Millis, true),
                        }));
                    } else {
                        let line = [
                            field(&name),
                            field(plan),
                            field(&credit.usage_window()),
                            field(&credit.used_percent_text()),
                            "-".to_owned(),
                        ]
                        .join("\t");
                        let _ = writeln!(out, "{line}");
                    }
                }
                Ok(None) => {
                    let billing = match profile.auth_kind {
                        ProfileAuthKind::Vertex => {
                            "Vertex AI profiles are billed by Google Cloud and have".to_owned()
                        }
                        ProfileAuthKind::ApiKey => {
                            "Console API key profiles are billed per token and have".to_owned()
                        }
                        ProfileAuthKind::ConsoleLogin => {
                            ConsoleLogin::organization_name(profile, home)
                                .map(|org| {
                                    format!("Console login · {org} is billed per token and has")
                                })
                                .unwrap_or_else(|| {
                                    "Console login profiles are billed per token and have"
                                        .to_owned()
                                })
                        }
                        _ => "This profile has".to_owned(),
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
                }
                Err(error) => {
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
                let has_inference_token = AccountAvailability::needs_sign_in(&reason)
                    && MintTokenStore::has_usable_token(profile, home, Utc::now());
                let note = if has_inference_token {
                    format!(
                        "inference token active; sign in to refresh quota; showing reading from {}.",
                        age_text(reading.snapshot.fetched_at)
                    )
                } else {
                    format!(
                        "{}; showing reading from {}.",
                        stale_reason(&reason),
                        age_text(reading.snapshot.fetched_at)
                    )
                };
                if as_json {
                    let mut row = json!({
                        "profile": name,
                        "command": profile.command,
                        "status": "cached",
                        "plan": reading.plan().display_name(),
                        "planKey": reading.plan().raw_name(),
                        "reading": reading,
                        "note": note,
                        "errorCode": reason.code(),
                    });
                    if has_inference_token {
                        row["hasInferenceToken"] = json!(true);
                    }
                    json_rows.push(row);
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
                let has_inference_token = AccountAvailability::needs_sign_in(&error)
                    && MintTokenStore::has_usable_token(profile, home, Utc::now());
                if has_inference_token {
                    let note = "inference token active (usable with claudock run); sign in to monitor subscription quota.";
                    if as_json {
                        json_rows.push(json!({
                            "profile": name,
                            "command": profile.command,
                            "status": "skipped",
                            "hasInferenceToken": true,
                            "note": note,
                            "errorCode": error.code(),
                        }));
                    } else {
                        write_error(&format!("{}: {note}", field(&name)));
                    }
                } else {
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
    home: &Path,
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
            let kind = match profile.auth_kind {
                ProfileAuthKind::Vertex => "vertex",
                ProfileAuthKind::ApiKey => "api-key",
                _ => "console-login",
            };
            let credit = match APICreditStore::status(profile, home) {
                Ok(Some(c)) => c,
                Ok(None) => {
                    write_error(&format!(
                        "{}: not listed; set its local credit or budget to track it: claudock profile set-credit {} AMOUNT",
                        field(&name),
                        field(&name)
                    ));
                    continue;
                }
                Err(err) => {
                    write_error(&format!("{}: {err}", field(&name)));
                    continue;
                }
            };
            if !AccountAvailability::classify_with_credit(
                profile,
                None,
                None,
                Some(&credit),
                false,
                now,
            )
            .has_room()
            {
                continue;
            }
            let plan = if profile.auth_kind == ProfileAuthKind::Vertex {
                "Vertex AI"
            } else {
                APICreditStatus::PLAN
            };
            rows.push(AvailableRow {
                name,
                kind,
                plan,
                left: credit.left_text(),
                limit: "Credit".to_owned(),
                resets: "-".to_owned(),
                rank: -2.0 + (1.0 - credit.fraction()),
            });
            continue;
        }

        let result = fetcher.reading(profile, max_age, |p| subscription_reading(p, home));
        let (reading, error, has_inference_token) = match result {
            UsageResult::Current(r) => (r, None, false),
            UsageResult::Cached(r, reason) => {
                let has_token = AccountAvailability::needs_sign_in(&reason)
                    && MintTokenStore::has_usable_token(profile, home, now);
                if has_token {
                    write_error(&format!(
                        "{}: not listed; inference token active (usable with claudock run), no live subscription quota to compare.",
                        field(&name)
                    ));
                } else {
                    write_error(&format!(
                        "{}: {}; using reading from {}.",
                        field(&name),
                        stale_reason(&reason),
                        age_text(r.snapshot.fetched_at)
                    ));
                }
                (r, Some(reason), has_token)
            }
            UsageResult::Failed(err) => {
                if AccountAvailability::needs_sign_in(&err)
                    && MintTokenStore::has_usable_token(profile, home, now)
                {
                    write_error(&format!(
                        "{}: not listed; inference token active (usable with claudock run), no live subscription quota to compare.",
                        field(&name)
                    ));
                } else {
                    write_error(&format!("{}: not listed; {err}", field(&name)));
                }
                continue;
            }
        };

        let status = AccountAvailability::classify_with_options(
            profile,
            Some(&reading.snapshot),
            error.as_ref(),
            None,
            false,
            has_inference_token,
            now,
        );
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

fn parse_run_args(args: &[String]) -> Result<Command, String> {
    let Some(selector_raw) = args.first() else {
        return Err("Unknown command or unexpected arguments.".to_owned());
    };
    let selector = parse_selector(selector_raw)?;
    let mut rest = &args[1..];
    let allow_cross_provider_resume =
        rest.first().map(String::as_str) == Some(CROSS_PROVIDER_RESUME_FLAG);
    if allow_cross_provider_resume {
        rest = &rest[1..];
    }
    if rest.is_empty() {
        return Ok(Command::Run {
            selector,
            claude_args: Vec::new(),
            allow_cross_provider_resume,
        });
    }
    if rest[0] != "--" {
        return Err(format!(
            "Separate Claude arguments with '--': claudock run NAME [{CROSS_PROVIDER_RESUME_FLAG}] -- CLAUDE_ARGS."
        ));
    }
    let claude_args = rest[1..].to_vec();
    if claude_args.iter().any(|a| a.as_bytes().contains(&0)) {
        return Err("A vendor argument contains an invalid character.".to_owned());
    }
    Ok(Command::Run {
        selector,
        claude_args,
        allow_cross_provider_resume,
    })
}

fn parse_bound_launch_args(args: &[String]) -> Result<Command, String> {
    if args.len() < 3 {
        return Err("Invalid bound profile launch.".to_owned());
    }
    let profile_id = parse_selector(&args[0])?;
    let service_name = &args[1];
    let valid_service = service_name == "Claude Code-credentials"
        || service_name
            .strip_prefix("Claude Code-credentials-")
            .is_some_and(|hex| {
                hex.len() == 8 && hex.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
            });
    let mode = args[2].as_str();
    if !valid_service || !matches!(mode, "run" | "login") {
        return Err("Invalid bound profile launch.".to_owned());
    }
    let login = mode == "login";
    let claude_args = if args.len() == 3 {
        Vec::new()
    } else if args[3] == "--" {
        if login && args.len() > 4 {
            return Err("Invalid bound profile launch.".to_owned());
        }
        args[4..].to_vec()
    } else {
        return Err("Invalid bound profile launch.".to_owned());
    };
    if claude_args.iter().any(|a| a.as_bytes().contains(&0)) {
        return Err("Invalid bound profile launch.".to_owned());
    }
    Ok(Command::BoundLaunch {
        profile_id,
        service_name: service_name.clone(),
        login,
        claude_args,
    })
}

fn api_key_sign_in_message(name: &str) -> String {
    format!(
        "'{name}' uses a Console API key and has no Claude sign-in. Replace its key with: claudock profile set-key {name} — or sign in to its Anthropic Console account instead: claudock profile login {name} --console"
    )
}

fn endpoint_sign_in_message(name: &str) -> String {
    format!(
        "'{name}' uses a third-party endpoint with its own key and has no Claude sign-in. Replace its key with: claudock profile set-key {name}"
    )
}

fn switch_to_console_sign_in(profile: &Profile, home: &Path) -> Result<ExitCode, (u8, String)> {
    let executable = ClaudeExecutable::find(None, None, home).ok_or_else(|| {
        (
            1u8,
            "Claude Code was not found. Install Claude Code or locate its executable in Claudock Settings."
                .to_owned(),
        )
    })?;
    let inherited = LaunchCommand::inherited_env();
    let environment =
        LaunchCommand::environment(profile, &inherited).map_err(|e| (1u8, e.to_string()))?;
    let args: Vec<String> = CONSOLE_SIGN_IN_ARGS
        .iter()
        .map(|s| (*s).to_owned())
        .collect();
    let _ = io::stdout().flush();
    let status = APICreditLaunch::supervise(&executable, &args, &environment)
        .map_err(|e| (1u8, e.to_string()))?;
    if status != 0 {
        write_error(&format!(
            "The Console sign-in did not finish; {} still uses its Console API key.",
            profile.name()
        ));
        return Ok(ExitCode::from(status as u8));
    }
    let signed_in = ConsoleLogin::is_signed_in(profile, home).map_err(|e| (1u8, e.to_string()))?;
    if !signed_in {
        write_error(&format!(
            "Claude Code finished without saving a Console sign-in; {} still uses its Console API key.",
            profile.name()
        ));
        return Ok(ExitCode::from(1));
    }
    let switched =
        ProfileManager::set_auth_kind(ProfileAuthKind::ConsoleLogin, profile, home, |_| Ok(()))
            .map_err(|e| (1u8, e.to_string()))?;
    let service = APIKeyStore::service_name(profile);
    println!(
        "{} now uses its Anthropic Console account sign-in; Claudock no longer passes it the saved Console API key.",
        switched.name()
    );
    println!(
        "The key stays in Keychain under service {service}. To delete it: security delete-generic-password -s {service}"
    );
    Ok(ExitCode::SUCCESS)
}

fn launch_profile(
    profile: &Profile,
    arguments: &[String],
    sign_in: bool,
    notice: Option<&str>,
    allow_cross_provider_resume: bool,
    home: &Path,
) -> Result<ExitCode, (u8, String)> {
    let inherited = LaunchCommand::inherited_env();

    // Codex launches isolate environment, set CODEX_HOME, and direct execve `codex`.
    if profile.auth_kind == ProfileAuthKind::Codex {
        let executable =
            ClaudeExecutable::find_program("codex", None, None, home).ok_or_else(|| {
                (
                    1u8,
                    "Codex was not found. Install Codex or add it to PATH.".to_owned(),
                )
            })?;
        let environment =
            LaunchCommand::environment(profile, &inherited).map_err(|e| (1u8, e.to_string()))?;
        let err = LaunchCommand::exec(&executable, arguments, &environment);
        return Err((1u8, format!("Could not launch Codex: {err}.")));
    }

    let cwd = env::current_dir()
        .map(|p| p.to_string_lossy().into_owned())
        .map_err(|_| {
            (
                1u8,
                "Could not resolve the current working directory.".to_owned(),
            )
        })?;
    let home_str = home.to_string_lossy();

    // Endpoint launch argument, settings, override, and cross-provider resume checks run first
    // so a refused launch exits 2 before reading credentials or starting anything.
    let mut claude_arguments = arguments.to_vec();
    if profile.auth_kind.is_endpoint()
        && !sign_in
        && let Some(endpoint) = profile.endpoint.as_ref()
    {
        EndpointLaunch::check_model_arguments(arguments, endpoint).map_err(|err| match err {
            EndpointLaunchError::ModelNotAllowed { option, pinned } => (
                2u8,
                format!(
                    "{} is pinned to the model {pinned}; {option} can name only that model. Leave {option} out, or pin another model with: claudock profile set-endpoint {} --model MODEL",
                    profile.name(),
                    profile.name()
                ),
            ),
            other => (2u8, other.to_string()),
        })?;
        claude_arguments =
            EndpointLaunch::arguments(arguments, endpoint, &profile.config_directory, &cwd)
                .map_err(|err| {
                    (
                        2u8,
                        format!(
                            "{}: {err} Claudock passes its own --settings to pin the endpoint's model; keep other settings in yours.",
                            profile.name()
                        ),
                    )
                })?;
        if let Some(ov) = EndpointLaunch::overriding_settings(
            endpoint,
            &profile.config_directory,
            &cwd,
            &home_str,
        )
        .into_iter()
        .next()
        {
            let msg = if ov.key == EndpointLaunch::UNREADABLE_SETTINGS {
                format!(
                    "{}: Claudock cannot check {}: it must be one JSON object of at most 4 MiB, without comments, trailing commas, or a name given twice. Fix or remove it.",
                    profile.name(),
                    ov.file
                )
            } else if ov.key.ends_with("ANTHROPIC_AUTH_TOKEN") {
                format!(
                    "{}: {} sets {}, which Claude Code would send to {} instead of the endpoint key. Remove it from that file.",
                    profile.name(),
                    ov.file,
                    ov.key,
                    endpoint.host()
                )
            } else {
                format!(
                    "{}: {} sets {}, which would override what Claudock pins for {}. Remove it from that file.",
                    profile.name(),
                    ov.file,
                    ov.key,
                    endpoint.host()
                )
            };
            return Err((2u8, msg));
        }
        if !allow_cross_provider_resume {
            match EndpointSession::check(
                arguments,
                &cwd,
                &profile.config_directory,
                &inherited,
                &endpoint.model,
            ) {
                EndpointSessionOutcome::OtherModels { session, models } => {
                    return Err((
                        2u8,
                        format!(
                            "{} runs on {}, but the session {session} has replies from {}. A long session made with other models can fail there, for example when Claude Code compacts it. Start a new session, or resume it anyway with: claudock run {} {CROSS_PROVIDER_RESUME_FLAG} -- CLAUDE_ARGS",
                            profile.name(),
                            endpoint.host(),
                            models.join(", "),
                            profile.name()
                        ),
                    ));
                }
                EndpointSessionOutcome::Uncheckable => {
                    write_error(&format!(
                        "{}: the session picker or a remote session can load a session other models replied in, which can fail on {}; Claudock checks only --continue and --resume with a session ID, title, or .jsonl path.",
                        profile.name(),
                        endpoint.host()
                    ));
                }
                EndpointSessionOutcome::Clear => {}
            }
        }
    }

    let executable = ClaudeExecutable::find(None, None, home).ok_or_else(|| {
        (
            1u8,
            "Claude Code was not found. Install Claude Code or locate its executable in Claudock Settings."
                .to_owned(),
        )
    })?;
    let mut environment =
        LaunchCommand::environment(profile, &inherited).map_err(|e| (1u8, e.to_string()))?;

    let credential =
        InferenceTokenPolicy::launch_credential(profile, arguments, sign_in, home, Utc::now())
            .map_err(|err| match err {
                InferenceTokenPolicyError::MintToken(MintTokenError::TokenExpired) => (
                    1u8,
                    format!(
                        "The inference token saved for '{}' has expired. Make a new one: claudock profile setup-token {}, then pbpaste | claudock profile set-token {}.",
                        profile.name(),
                        profile.name(),
                        profile.name()
                    ),
                ),
                InferenceTokenPolicyError::MintToken(
                    MintTokenError::AccountMismatch | MintTokenError::AccountChanged,
                ) => (
                    1u8,
                    format!(
                        "{}'s saved inference token belongs to a different account than its current Claude login. Sign in with the token's account: claudock profile login {} — or make a new token: claudock profile setup-token {}, then pbpaste | claudock profile set-token {}.",
                        profile.name(),
                        profile.name(),
                        profile.name(),
                        profile.name()
                    ),
                ),
                other => (1u8, other.to_string()),
            })?;

    let mut counted = false;
    match credential {
        LaunchCredential::ConsoleAPIKey => {
            let key = APIKeyStore::environment_key(profile, home)
                .map_err(|e| (1u8, e.to_string()))?
                .ok_or_else(|| {
                    (
                        1u8,
                        format!(
                            "No Console API key is saved for '{}'. Save one with: claudock profile set-key {}",
                            profile.name(),
                            profile.name()
                        ),
                    )
                })?;
            environment.insert("ANTHROPIC_API_KEY".to_owned(), key);
            counted = true;
        }
        LaunchCredential::ConsoleLogin => {
            let signed_in =
                ConsoleLogin::is_signed_in(profile, home).map_err(|e| (1u8, e.to_string()))?;
            if !signed_in {
                return Err((
                    1u8,
                    format!(
                        "{} is not signed in to a Console account. Sign in with: claudock profile login {}",
                        profile.name(),
                        profile.name()
                    ),
                ));
            }
            counted = true;
        }
        LaunchCredential::Vertex => {
            counted = true;
        }
        LaunchCredential::EndpointKey => {
            let endpoint = profile.endpoint.as_ref().ok_or_else(|| {
                (
                    1u8,
                    format!(
                        "No endpoint key is saved for '{}'. Save one with: claudock profile set-key {}",
                        profile.name(),
                        profile.name()
                    ),
                )
            })?;
            let key = EndpointKeyStore::environment_key(profile, home)
                .map_err(|e| (1u8, e.to_string()))?
                .ok_or_else(|| {
                    (
                        1u8,
                        format!(
                            "No endpoint key is saved for '{}'. Save one with: claudock profile set-key {}",
                            profile.name(),
                            profile.name()
                        ),
                    )
                })?;
            environment = EndpointLaunch::environment(&environment, endpoint, &key);
        }
        LaunchCredential::InferenceToken(token) => {
            environment.insert("CLAUDE_CODE_OAUTH_TOKEN".to_owned(), token);
        }
        LaunchCredential::ProfileLogin | LaunchCredential::Codex => {}
    }

    if !sign_in && profile.discovery_note.is_none() && !profile.is_vertex {
        for warning in SharedProfileWorkspace::sync_for_launch(profile, home) {
            write_error(&warning);
        }
    }

    if let Some(msg) = notice {
        let mut err = io::stderr().lock();
        let _ = writeln!(err, "{}", field(msg));
    }
    let _ = io::stdout().flush();

    if counted {
        match APICreditLaunch::run(
            profile,
            &executable,
            &claude_arguments,
            &environment,
            &cwd,
            home,
            write_error,
        ) {
            Ok(status) => return Ok(ExitCode::from(status as u8)),
            Err(APICreditLaunchError::ReceiverUnavailable) => {
                let label = if profile.auth_kind == ProfileAuthKind::Vertex {
                    "Vertex budget"
                } else {
                    "Console credit"
                };
                write_error(&format!(
                    "Could not start Claudock's local usage receiver; this run's spend is not counted toward the {label}."
                ));
            }
            Err(err @ APICreditLaunchError::LaunchFailed(_)) => {
                return Err((1u8, err.to_string()));
            }
        }
    }

    let err = LaunchCommand::exec(&executable, &claude_arguments, &environment);
    Err((1u8, format!("Could not launch Claude Code: {err}.")))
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
        .map(|ch| if is_control_or_format(ch) { ' ' } else { ch })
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
  claudock profile add NAME [--directory ABS_PATH]
  claudock profile add NAME --api-key [--directory ABS_PATH]
  claudock profile add NAME --console [--directory ABS_PATH]
  claudock profile add NAME --vertex --project PROJECT_ID --region REGION [--adc ABS_PATH] [--directory ABS_PATH]
  claudock profile add NAME --endpoint URL --model MODEL [--behaves-as CATALOG_MODEL]
  claudock profile add NAME --codex [--directory ABS_PATH]
  claudock profile set-key NAME
  claudock profile set-endpoint NAME [--endpoint URL] [--model MODEL] [--behaves-as CATALOG_MODEL|none]
  claudock profile set-credit NAME AMOUNT
  claudock profile set-token NAME [--expires ISO8601_DATE]
  claudock profile setup-token NAME
  claudock profile tokens
  claudock profile clear-token NAME
  claudock profile rename NAME NEWNAME
  claudock profile remove NAME
  claudock profile login NAME [--console]
  claudock profile swap --from NAME (--session ID | --continue) [--cwd DIR] [--max-used PCT] [--exclude NAME]... [--prefer NAME]... [--prompt TEXT] [--dry-run] [-- CLAUDE_ARGS...]
  claudock profile sync [--dry-run] [--json] [--no-mcp-oauth]
  claudock profile import-shell
  claudock run NAME [--allow-cross-provider-resume] [-- CLAUDE_ARGS...]
  claudock launch-bound PROFILE_ID SERVICE_NAME (run|login) [-- CLAUDE_ARGS...]
  claudock usage [--max-age SECONDS | --fresh] [--json]
  claudock available [--names] [--max-age SECONDS | --fresh]
  claudock require-token on|off|status
  claudock shell enable|disable|status|profile-names
  claudock version

Keys and tokens are read from standard input, never from arguments.
Removal keeps Claude data and credentials, listing any retained Keychain items.";
