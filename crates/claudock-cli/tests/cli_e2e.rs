use serde_json::{Value, json};
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use tempfile::TempDir;
use uuid::Uuid;

fn cli_bin() -> &'static str {
    env!("CARGO_BIN_EXE_claudock")
}

struct CliSandbox {
    home: TempDir,
    cred_store_path: PathBuf,
}

impl CliSandbox {
    fn new() -> Self {
        let home = tempfile::tempdir().expect("temp home");
        let claudock_dir = home.path().join("Library/Application Support/Claudock");
        fs::create_dir_all(&claudock_dir).expect("create claudock dir");
        fs::set_permissions(&claudock_dir, fs::Permissions::from_mode(0o700)).unwrap();
        let cred_store_path = claudock_dir.join("credentials.json");
        Self {
            home,
            cred_store_path,
        }
    }

    fn claudock_dir(&self) -> PathBuf {
        self.home
            .path()
            .join("Library/Application Support/Claudock")
    }

    fn write_profiles(&self, profiles_json: &Value, codex_json: Option<&Value>) {
        let dir = self.claudock_dir();
        fs::write(
            dir.join("profiles.json"),
            serde_json::to_vec_pretty(profiles_json).unwrap(),
        )
        .unwrap();
        if let Some(codex) = codex_json {
            fs::write(
                dir.join("codex-profiles.json"),
                serde_json::to_vec_pretty(codex).unwrap(),
            )
            .unwrap();
        }
    }

    #[cfg(feature = "test-endpoints")]
    fn write_credentials_store(&self, items: &Value) {
        let doc = json!({
            "version": 1,
            "items": items,
        });
        fs::write(
            &self.cred_store_path,
            serde_json::to_vec_pretty(&doc).unwrap(),
        )
        .unwrap();
        fs::set_permissions(&self.cred_store_path, fs::Permissions::from_mode(0o600)).unwrap();
    }

    fn run(&self, args: &[&str], extra_env: &[(&str, &str)]) -> Output {
        self.run_with_stdin(args, extra_env, None)
    }

    fn run_with_stdin(
        &self,
        args: &[&str],
        extra_env: &[(&str, &str)],
        stdin_bytes: Option<&[u8]>,
    ) -> Output {
        use std::io::Write as _;
        use std::process::Stdio;
        let mut cmd = Command::new(cli_bin());
        cmd.args(args)
            .env_clear()
            .env("HOME", self.home.path())
            .env("PATH", "/usr/bin:/bin")
            .env(
                "CLAUDOCK_CREDENTIAL_STORE",
                format!("file:{}", self.cred_store_path.display()),
            )
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        for (k, v) in extra_env {
            cmd.env(k, v);
        }
        if let Some(input) = stdin_bytes {
            cmd.stdin(Stdio::piped());
            let mut child = cmd.spawn().expect("spawn claudock");
            child
                .stdin
                .take()
                .unwrap()
                .write_all(input)
                .expect("write stdin");
            child.wait_with_output().expect("wait claudock")
        } else {
            cmd.stdin(Stdio::null());
            cmd.output().expect("run claudock")
        }
    }
}

fn make_account_dir(home: &Path, name: &str) -> String {
    let dir = home.join("accounts").join(name);
    fs::create_dir_all(&dir).unwrap();
    fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)).unwrap();
    dir.to_string_lossy().into_owned()
}

#[test]
fn version_and_argument_validation() {
    let sb = CliSandbox::new();
    let v1 = sb.run(&["version"], &[]);
    assert_eq!(v1.status.code(), Some(0));
    assert_eq!(String::from_utf8_lossy(&v1.stdout), "Claudock 1.7.1\n");

    let v2 = sb.run(&["--version"], &[]);
    assert_eq!(v2.status.code(), Some(0));
    assert_eq!(String::from_utf8_lossy(&v2.stdout), "Claudock 1.7.1\n");

    for bad in [
        &["usage", "--max-age"][..],
        &["usage", "--max-age", "-1"][..],
        &["usage", "--max-age", "86401"][..],
        &["usage", "--max-age", "abc"][..],
        &["usage", "--fresh", "--max-age", "5"][..],
        &["available", "--max-age", "--names", "10"][..],
        &["version", "extra"][..],
    ] {
        let out = sb.run(bad, &[]);
        assert_eq!(out.status.code(), Some(2), "args {bad:?} must exit 2");
        assert!(out.stdout.is_empty());
        assert!(String::from_utf8_lossy(&out.stderr).contains("claudock help"));
    }
}

#[test]
fn profile_list_matches_swift_and_codex_columns() {
    let sb = CliSandbox::new();
    let default_dir = make_account_dir(sb.home.path(), "default");
    let work_dir = make_account_dir(sb.home.path(), "work");
    let ds_dir = make_account_dir(sb.home.path(), "deepseek");
    let vx_dir = make_account_dir(sb.home.path(), "vertex");
    let codex_dir = make_account_dir(sb.home.path(), "codex-ops");

    sb.write_profiles(
        &json!({
            "version": 4,
            "subscriptionOnlyMigration": 1,
            "suppressedCommands": [],
            "suppressedDirectories": [],
            "profiles": [
                {
                    "command": "claude",
                    "configDirectory": default_dir,
                    "isVertex": false,
                    "managed": false,
                    "registryID": Uuid::new_v4().to_string().to_uppercase(),
                },
                {
                    "command": "claude-work",
                    "configDirectory": work_dir,
                    "isVertex": false,
                    "managed": true,
                    "registryID": Uuid::new_v4().to_string().to_uppercase(),
                },
                {
                    "command": "claude-deepseek",
                    "configDirectory": ds_dir,
                    "isVertex": false,
                    "managed": true,
                    "registryID": Uuid::new_v4().to_string().to_uppercase(),
                    "authKind": "endpoint",
                    "endpoint": {
                        "baseURL": "https://api.deepseek.com/anthropic",
                        "model": "deepseek-flash",
                        "behavesAs": "claude-sonnet-4-6"
                    }
                },
                {
                    "command": "claude-vx",
                    "configDirectory": vx_dir,
                    "isVertex": false,
                    "managed": true,
                    "registryID": Uuid::new_v4().to_string().to_uppercase(),
                    "authKind": "vertex",
                    "vertex": {
                        "project": "my-gcp-project",
                        "region": "us-east5"
                    }
                }
            ]
        }),
        Some(&json!({
            "version": 1,
            "suppressedCommands": [],
            "suppressedDirectories": [],
            "profiles": [
                {
                    "command": "codex-ops",
                    "configDirectory": codex_dir,
                    "isVertex": false,
                    "managed": true,
                    "registryID": Uuid::new_v4().to_string().to_uppercase(),
                    "authKind": "codex"
                }
            ]
        })),
    );

    let out = sb.run(&["profile", "list"], &[]);
    assert_eq!(out.status.code(), Some(0));
    let stdout = String::from_utf8(out.stdout).unwrap();
    let lines: Vec<&str> = stdout.lines().collect();
    assert_eq!(
        lines[0],
        "PROFILE\tSELECTOR\tKIND\tCONFIG_DIRECTORY\tENDPOINT"
    );
    assert_eq!(lines.len(), 6);
    assert!(lines[1].starts_with("default\tclaude\timported\t"));
    assert!(lines[2].contains("deepseek\tclaude-deepseek\tendpoint\t"));
    assert!(
        lines[2].ends_with("\tapi.deepseek.com · deepseek-flash · behaves as claude-sonnet-4-6")
    );
    assert!(lines[3].contains("vx\tclaude-vx\tvertex\t"));
    assert!(lines[3].ends_with("\tmy-gcp-project · us-east5"));
    assert!(lines[4].starts_with("work\tclaude-work\tmanaged\t"));
    assert!(lines[5].starts_with("ops\tcodex-ops\tcodex\t"));
}

#[cfg(feature = "test-endpoints")]
mod usage_http_e2e {
    use super::*;
    use claudock_core::profile::service_name;
    use std::collections::HashMap;
    use std::io::{BufRead, BufReader, Write};
    use std::net::TcpListener;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex};
    use std::thread;
    use std::time::{Duration, SystemTime, UNIX_EPOCH};

    const SESSION_RESET: &str = "2031-03-04T05:06:07Z";
    const WEEKLY_RESET: &str = "2031-03-09T00:00:00Z";

    #[derive(Clone)]
    struct StubAnswer {
        status: u16,
        session: f64,
        weekly: f64,
        retry_after: Option<String>,
    }

    struct StubServer {
        url: String,
        stop: Arc<AtomicBool>,
        answers: Arc<Mutex<HashMap<String, StubAnswer>>>,
        requests: Arc<Mutex<Vec<String>>>,
        handle: Option<thread::JoinHandle<()>>,
    }

    impl StubServer {
        fn start(tokens: HashMap<String, String>) -> Self {
            let listener = TcpListener::bind("127.0.0.1:0").expect("bind 127.0.0.1:0");
            listener.set_nonblocking(true).unwrap();
            let addr = listener.local_addr().unwrap();
            let url = format!("http://127.0.0.1:{}/api/oauth/usage", addr.port());

            let stop = Arc::new(AtomicBool::new(false));
            let answers: Arc<Mutex<HashMap<String, StubAnswer>>> =
                Arc::new(Mutex::new(HashMap::new()));
            let requests: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));

            let stop_c = Arc::clone(&stop);
            let answers_c = Arc::clone(&answers);
            let requests_c = Arc::clone(&requests);

            let handle = thread::spawn(move || {
                while !stop_c.load(Ordering::Relaxed) {
                    match listener.accept() {
                        Ok((mut stream, _)) => {
                            stream.set_read_timeout(Some(Duration::from_secs(2))).ok();
                            let mut reader = BufReader::new(stream.try_clone().unwrap());
                            let mut req_line = String::new();
                            if reader.read_line(&mut req_line).is_err() {
                                continue;
                            }
                            let path = req_line.split_whitespace().nth(1).unwrap_or("");
                            let mut auth = String::new();
                            let mut beta = String::new();
                            loop {
                                let mut line = String::new();
                                if reader.read_line(&mut line).unwrap_or(0) == 0 || line == "\r\n" {
                                    break;
                                }
                                if let Some((k, v)) = line.split_once(':') {
                                    let key = k.trim().to_ascii_lowercase();
                                    let val = v.trim().to_owned();
                                    if key == "authorization" {
                                        auth = val;
                                    } else if key == "anthropic-beta" {
                                        beta = val;
                                    }
                                }
                            }

                            let bearer = auth.strip_prefix("Bearer ").unwrap_or("");
                            let name = tokens.get(bearer).cloned();
                            let answer =
                                if path == "/api/oauth/usage"
                                    && beta == "oauth-2025-04-20"
                                    && let Some(ref who) = name
                                {
                                    requests_c.lock().unwrap().push(who.clone());
                                    answers_c.lock().unwrap().get(who).cloned().unwrap_or(
                                        StubAnswer {
                                            status: 200,
                                            session: 0.0,
                                            weekly: 0.0,
                                            retry_after: None,
                                        },
                                    )
                                } else {
                                    StubAnswer {
                                        status: 401,
                                        session: 0.0,
                                        weekly: 0.0,
                                        retry_after: None,
                                    }
                                };

                            let body = if answer.status == 200 {
                                serde_json::to_vec(&json!({
                                    "five_hour": {"utilization": answer.session, "resets_at": SESSION_RESET},
                                    "seven_day": {"utilization": answer.weekly, "resets_at": WEEKLY_RESET}
                                }))
                                .unwrap()
                            } else {
                                serde_json::to_vec(&json!({
                                    "type": "error",
                                    "error": {"type": "rate_limit_error"}
                                }))
                                .unwrap()
                            };
                            let mut resp = format!(
                                "HTTP/1.1 {} OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n",
                                answer.status,
                                body.len()
                            );
                            if let Some(ra) = answer.retry_after {
                                resp.push_str(&format!("Retry-After: {ra}\r\n"));
                            }
                            resp.push_str("\r\n");
                            let _ = stream.write_all(resp.as_bytes());
                            let _ = stream.write_all(&body);
                            let _ = stream.flush();
                        }
                        Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                            thread::sleep(Duration::from_millis(5));
                        }
                        Err(_) => break,
                    }
                }
            });

            Self {
                url,
                stop,
                answers,
                requests,
                handle: Some(handle),
            }
        }

        fn set(
            &self,
            name: &str,
            status: u16,
            session: f64,
            weekly: f64,
            retry_after: Option<&str>,
        ) {
            self.answers.lock().unwrap().insert(
                name.to_owned(),
                StubAnswer {
                    status,
                    session,
                    weekly,
                    retry_after: retry_after.map(str::to_owned),
                },
            );
        }

        fn count(&self, name: Option<&str>) -> usize {
            let guard = self.requests.lock().unwrap();
            match name {
                Some(target) => guard.iter().filter(|n| n.as_str() == target).count(),
                None => guard.len(),
            }
        }
    }

    impl Drop for StubServer {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::Relaxed);
            if let Some(h) = self.handle.take() {
                let _ = h.join();
            }
        }
    }

    fn future_ms() -> i64 {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs();
        ((now + 86_400) * 1000) as i64
    }

    fn expired_ms() -> i64 {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs();
        ((now - 600) * 1000) as i64
    }

    #[test]
    fn blackbox_usage_caching_cooldown_expired_endpoint_and_available() {
        let sb = CliSandbox::new();
        let alpha_dir = make_account_dir(sb.home.path(), "alpha");
        let bravo_dir = make_account_dir(sb.home.path(), "bravo");
        let charlie_dir = make_account_dir(sb.home.path(), "charlie");
        let endpoint_dir = make_account_dir(sb.home.path(), "deepseek");

        sb.write_profiles(
            &json!({
                "version": 3,
                "subscriptionOnlyMigration": 1,
                "suppressedCommands": [],
                "suppressedDirectories": [],
                "profiles": [
                    {
                        "command": "claude",
                        "configDirectory": "",
                        "isVertex": false,
                        "discoveryNote": "Needs import",
                        "managed": false,
                        "registryID": Uuid::new_v4().to_string().to_uppercase()
                    },
                    {
                        "command": "claude-alpha",
                        "configDirectory": alpha_dir,
                        "isVertex": false,
                        "managed": true,
                        "registryID": Uuid::new_v4().to_string().to_uppercase()
                    },
                    {
                        "command": "claude-bravo",
                        "configDirectory": bravo_dir,
                        "isVertex": false,
                        "managed": true,
                        "registryID": Uuid::new_v4().to_string().to_uppercase()
                    },
                    {
                        "command": "claude-charlie",
                        "configDirectory": charlie_dir,
                        "isVertex": false,
                        "managed": true,
                        "registryID": Uuid::new_v4().to_string().to_uppercase()
                    },
                    {
                        "command": "claude-deepseek",
                        "configDirectory": endpoint_dir,
                        "isVertex": false,
                        "managed": true,
                        "registryID": Uuid::new_v4().to_string().to_uppercase(),
                        "authKind": "endpoint",
                        "endpoint": {
                            "baseURL": "https://api.deepseek.com/anthropic",
                            "model": "deepseek-flash"
                        }
                    }
                ]
            }),
            None,
        );

        let alpha_tok = "e2e-token-alpha-secret";
        let bravo_tok = "e2e-token-bravo-secret";
        let charlie_tok = "e2e-token-charlie-secret";

        let alpha_svc = service_name("claude-alpha", &alpha_dir);
        let bravo_svc = service_name("claude-bravo", &bravo_dir);
        let charlie_svc = service_name("claude-charlie", &charlie_dir);

        sb.write_credentials_store(&json!({
            alpha_svc.clone(): serde_json::to_string(&json!({
                "claudeAiOauth": {
                    "accessToken": alpha_tok,
                    "refreshToken": "e2e-refresh-alpha",
                    "expiresAt": future_ms(),
                    "scopes": ["user:profile"],
                    "subscriptionType": "max",
                    "rateLimitTier": "default_claude_max_20x"
                }
            })).unwrap(),
            bravo_svc.clone(): serde_json::to_string(&json!({
                "claudeAiOauth": {
                    "accessToken": bravo_tok,
                    "refreshToken": "e2e-refresh-bravo",
                    "expiresAt": future_ms(),
                    "scopes": ["user:profile"],
                    "subscriptionType": "pro"
                }
            })).unwrap(),
            charlie_svc.clone(): serde_json::to_string(&json!({
                "claudeAiOauth": {
                    "accessToken": charlie_tok,
                    "refreshToken": "e2e-refresh-charlie",
                    "expiresAt": future_ms(),
                    "scopes": ["user:profile"],
                    "subscriptionType": "max",
                    "rateLimitTier": "default_claude_max_5x"
                }
            })).unwrap(),
        }));

        let mut token_map = HashMap::new();
        token_map.insert(alpha_tok.to_owned(), "alpha".to_owned());
        token_map.insert(bravo_tok.to_owned(), "bravo".to_owned());
        token_map.insert(charlie_tok.to_owned(), "charlie".to_owned());

        let stub = StubServer::start(token_map);
        stub.set("alpha", 200, 30.0, 20.0, None);
        stub.set("bravo", 200, 100.0, 40.0, None);
        stub.set("charlie", 200, 92.0, 10.0, None);

        let env = [("CLAUDOCK_TEST_USAGE_ENDPOINT", stub.url.as_str())];

        // 1. Fresh `usage` fetches all 3 subscription profiles, skips endpoint & default, writes cache.
        let first = sb.run(&["usage"], &env);
        assert_eq!(first.status.code(), Some(0));
        let stdout1 = String::from_utf8(first.stdout).unwrap();
        let stderr1 = String::from_utf8(first.stderr).unwrap();
        assert!(!stdout1.contains(alpha_tok) && !stderr1.contains(alpha_tok));
        assert!(stdout1.starts_with("PROFILE\tPLAN\tWINDOW\tUSED_PERCENT\tRESETS_UTC\n"));
        assert!(stdout1.contains("alpha\tMax 20×\t5-hour session\t30.00\t2031-03-04T05:06:07Z\n"));
        assert!(stdout1.contains("bravo\tPro\t5-hour session\t100.00\t2031-03-04T05:06:07Z\n"));
        assert!(stdout1.contains("charlie\tMax 5×\t5-hour session\t92.00\t2031-03-04T05:06:07Z\n"));
        assert!(stderr1.contains(
            "claudock: default: skipped; this profile does not support subscription usage."
        ));
        assert!(stderr1.contains(
            "claudock: deepseek: third-party endpoint (api.deepseek.com, deepseek-flash)"
        ));
        assert_eq!(stub.count(None), 3);

        // Verify `usage-cache.json` permissions (0600), no tokens, and Swift `.000Z` date parity.
        let cache_path = sb.claudock_dir().join("usage-cache.json");
        let cache_meta = fs::symlink_metadata(&cache_path).unwrap();
        assert_eq!(cache_meta.permissions().mode() & 0o777, 0o600);
        let cache_text = fs::read_to_string(&cache_path).unwrap();
        assert!(!cache_text.contains(alpha_tok));
        let cache_json: Value = serde_json::from_str(&cache_text).unwrap();
        assert_eq!(cache_json["version"], 1);
        let fetched_at = cache_json["profiles"][&alpha_svc]["reading"]["fetchedAt"]
            .as_str()
            .unwrap();
        assert!(
            fetched_at.ends_with('Z') && fetched_at.contains('.'),
            "expected Swift millisecond ISO-8601 date, got {fetched_at}"
        );
        assert_eq!(
            cache_json["profiles"][&alpha_svc]["reading"]["windows"][0]["resetsAt"],
            "2031-03-04T05:06:07.000Z"
        );

        // 2. Second `usage` reuses cache with 0 HTTP requests.
        let second = sb.run(&["usage"], &env);
        assert_eq!(second.status.code(), Some(0));
        assert_eq!(String::from_utf8(second.stdout).unwrap(), stdout1);
        assert_eq!(stub.count(None), 3);

        // 3. `usage --json` returns structured JSON without tokens.
        let json_out = sb.run(&["usage", "--json"], &env);
        assert_eq!(json_out.status.code(), Some(0));
        let parsed_json: Value = serde_json::from_slice(&json_out.stdout).unwrap();
        assert_eq!(parsed_json["profiles"].as_array().unwrap().len(), 5);

        // 4. `available` & `available --names` sort by headroom (alpha 70%, charlie 8%), exclude full bravo & endpoint.
        let avail = sb.run(&["available"], &env);
        assert_eq!(avail.status.code(), Some(0));
        let avail_out = String::from_utf8(avail.stdout).unwrap();
        assert_eq!(
            avail_out,
            concat!(
                "PROFILE\tKIND\tPLAN\tLEFT\tTIGHTEST_LIMIT\tRESETS_UTC\n",
                "alpha\tsubscription\tMax 20×\t70.00%\t5-hour session\t2031-03-04T05:06:07Z\n",
                "charlie\tsubscription\tMax 5×\t8.00%\t5-hour session\t2031-03-04T05:06:07Z\n"
            )
        );
        let names = sb.run(&["available", "--names"], &env);
        assert_eq!(names.status.code(), Some(0));
        assert_eq!(String::from_utf8(names.stdout).unwrap(), "alpha\ncharlie\n");

        // 5. 429 cooldown + stale cached fallback (exit 0) and no re-request during cooldown even with --fresh.
        stub.set("alpha", 200, 31.0, 21.0, None);
        stub.set("bravo", 429, 0.0, 0.0, Some("300"));
        stub.set("charlie", 200, 91.0, 11.0, None);

        let limited = sb.run(&["usage", "--fresh"], &env);
        assert_eq!(limited.status.code(), Some(0));
        let lim_out = String::from_utf8(limited.stdout).unwrap();
        let lim_err = String::from_utf8(limited.stderr).unwrap();
        assert!(lim_out.contains("bravo\tPro\t5-hour session\t100.00\t2031-03-04T05:06:07Z\n"));
        assert!(lim_err.contains("claudock: bravo: rate limited until "));
        assert_eq!(stub.count(Some("bravo")), 2);

        // Re-running --fresh during cooldown must NOT hit bravo again.
        let during_cd = sb.run(&["usage", "--fresh"], &env);
        assert_eq!(during_cd.status.code(), Some(0));
        assert_eq!(stub.count(Some("bravo")), 2);
        assert_eq!(stub.count(Some("alpha")), 3);

        // Verify retryAt in cache uses Swift millisecond ISO-8601 format.
        let cd_cache: Value =
            serde_json::from_str(&fs::read_to_string(&cache_path).unwrap()).unwrap();
        let retry_at = cd_cache["profiles"][&bravo_svc]["retryAt"]
            .as_str()
            .unwrap();
        assert!(retry_at.ends_with('Z') && retry_at.contains('.'));
        assert_eq!(cd_cache["profiles"][&bravo_svc]["rateLimits"], 1);

        // 6. All full -> `available --fresh` exits 1 and names next free profile.
        stub.set("alpha", 200, 100.0, 20.0, None);
        stub.set("charlie", 200, 100.0, 10.0, None);
        let none_avail = sb.run(&["available", "--fresh"], &env);
        assert_eq!(none_avail.status.code(), Some(1));
        let none_err = String::from_utf8(none_avail.stderr).unwrap();
        assert!(none_err.contains("No profile has usage left."));
        assert!(none_err.contains("is next free, at 2031-03-04T05:06:07Z."));

        // 7. Expired token with no cached reading -> error on stderr and exit 1.
        fs::remove_file(&cache_path).unwrap();
        sb.write_credentials_store(&json!({
            alpha_svc: serde_json::to_string(&json!({
                "claudeAiOauth": {
                    "accessToken": alpha_tok,
                    "refreshToken": "e2e-refresh-alpha",
                    "expiresAt": expired_ms(),
                    "scopes": ["user:profile"],
                    "subscriptionType": "max",
                    "rateLimitTier": "default_claude_max_20x"
                }
            })).unwrap(),
            bravo_svc: serde_json::to_string(&json!({
                "claudeAiOauth": {
                    "accessToken": bravo_tok,
                    "refreshToken": "e2e-refresh-bravo",
                    "expiresAt": future_ms(),
                    "scopes": ["user:profile"],
                    "subscriptionType": "pro"
                }
            })).unwrap(),
            charlie_svc: serde_json::to_string(&json!({
                "claudeAiOauth": {
                    "accessToken": charlie_tok,
                    "refreshToken": "e2e-refresh-charlie",
                    "expiresAt": future_ms(),
                    "scopes": ["user:profile"],
                    "subscriptionType": "max",
                    "rateLimitTier": "default_claude_max_5x"
                }
            })).unwrap(),
        }));
        stub.set("bravo", 200, 10.0, 20.0, None);
        let expired = sb.run(&["usage", "--fresh"], &env);
        assert_eq!(expired.status.code(), Some(1));
        let exp_err = String::from_utf8(expired.stderr).unwrap();
        assert!(exp_err.contains("claudock: alpha: Access token expired."));
        let exp_out = String::from_utf8(expired.stdout).unwrap();
        assert!(exp_out.contains("bravo\tPro\t5-hour session\t10.00\t2031-03-04T05:06:07Z\n"));
    }
}

#[test]
fn blackbox_profile_crud_all_six_kinds_shell_import_and_tombstones() {
    let sb = CliSandbox::new();
    fs::set_permissions(sb.home.path(), fs::Permissions::from_mode(0o700)).unwrap();

    // Seed ~/.zshrc before first use so bootstrap imports shell wrapper.
    let imported_dir = make_account_dir(sb.home.path(), "shell-wrapped");
    fs::write(
        sb.home.path().join(".zshrc"),
        format!("alias claude-legacy='CLAUDE_CONFIG_DIR={imported_dir} claude'\n"),
    )
    .unwrap();

    // 1. Add subscription, api-key, console, endpoint, vertex, and codex profiles.
    let add_sub = sb.run(&["profile", "add", "work"], &[]);
    assert_eq!(add_sub.status.code(), Some(0));
    assert!(String::from_utf8_lossy(&add_sub.stdout).contains("Added work."));

    let api_secret = "sk-ant-api03-e2e_secret_console_key_999";
    let add_key = sb.run_with_stdin(
        &["profile", "add", "billing", "--api-key"],
        &[],
        Some(format!("export ANTHROPIC_API_KEY='{api_secret}'\n").as_bytes()),
    );
    assert_eq!(add_key.status.code(), Some(0));
    assert!(!String::from_utf8_lossy(&add_key.stdout).contains(api_secret));
    assert!(!String::from_utf8_lossy(&add_key.stderr).contains(api_secret));

    let add_console = sb.run(&["profile", "add", "team", "--console"], &[]);
    assert_eq!(add_console.status.code(), Some(0));

    let ep_secret = "ds-e2e-endpoint-secret-key-888";
    let add_ep = sb.run_with_stdin(
        &[
            "profile",
            "add",
            "deepseek",
            "--endpoint",
            "HTTPS://API.DeepSeek.COM/anthropic/",
            "--model",
            "deepseek-flash[1m]",
            "--behaves-as",
            "claude-sonnet-4-6",
        ],
        &[],
        Some(format!("{ep_secret}\n").as_bytes()),
    );
    assert_eq!(add_ep.status.code(), Some(0));
    assert!(!String::from_utf8_lossy(&add_ep.stdout).contains(ep_secret));

    let add_vx = sb.run(
        &[
            "profile",
            "add",
            "gcp",
            "--vertex",
            "--project",
            "my-gcp-project",
            "--region",
            "us-east5",
        ],
        &[],
    );
    assert_eq!(add_vx.status.code(), Some(0));

    let add_cx = sb.run(&["profile", "add", "ops", "--codex"], &[]);
    assert_eq!(add_cx.status.code(), Some(0));

    // Explicit --directory import stays untouched (no symlinks created inside it).
    let explicit_dir = make_account_dir(sb.home.path(), "explicit-import");
    let add_explicit = sb.run(
        &["profile", "add", "ext", "--directory", &explicit_dir],
        &[],
    );
    assert_eq!(add_explicit.status.code(), Some(0));
    assert!(!Path::new(&explicit_dir).join("projects").exists());

    // 2. Verify profile list shows all kinds + shell-bootstrapped `legacy`.
    let listed = sb.run(&["profile", "list"], &[]);
    assert_eq!(listed.status.code(), Some(0));
    let list_out = String::from_utf8(listed.stdout).unwrap();
    assert!(list_out.contains("legacy\tclaude-legacy\timported\t"));
    assert!(list_out.contains("work\tclaude-work\tmanaged\t"));
    assert!(list_out.contains("billing\tclaude-billing\tapi-key\t"));
    assert!(list_out.contains("team\tclaude-team\tconsole-login\t"));
    assert!(list_out.contains("deepseek\tclaude-deepseek\tendpoint\t"));
    assert!(
        list_out.contains("api.deepseek.com · deepseek-flash[1m] · behaves as claude-sonnet-4-6")
    );
    assert!(list_out.contains("gcp\tclaude-gcp\tvertex\t"));
    assert!(list_out.contains("my-gcp-project · us-east5"));
    assert!(list_out.contains("ops\tcodex-ops\tcodex\t"));

    // 3. set-endpoint display and update (clearing behaves-as with `none`).
    let show_ep = sb.run(&["profile", "set-endpoint", "deepseek"], &[]);
    assert_eq!(show_ep.status.code(), Some(0));
    assert!(String::from_utf8_lossy(&show_ep.stdout).contains("behaves as claude-sonnet-4-6"));

    let upd_ep = sb.run(
        &[
            "profile",
            "set-endpoint",
            "deepseek",
            "--model",
            "deepseek-reasoner",
            "--behaves-as",
            "none",
        ],
        &[],
    );
    assert_eq!(upd_ep.status.code(), Some(0));
    assert!(String::from_utf8_lossy(&upd_ep.stdout).contains("deepseek-reasoner"));
    assert!(!String::from_utf8_lossy(&upd_ep.stdout).contains("behaves as"));

    // 4. Rename preserves directory and UUID; remove lists retained Keychain item & writes tombstone.
    let ren = sb.run(&["profile", "rename", "work", "studio"], &[]);
    assert_eq!(ren.status.code(), Some(0));

    let rm_billing = sb.run(&["profile", "remove", "billing"], &[]);
    assert_eq!(rm_billing.status.code(), Some(0));
    let rm_out = String::from_utf8(rm_billing.stdout).unwrap();
    assert!(rm_out.contains("Credentials left in Keychain."));
    assert!(rm_out.contains("Claudock Console API key"));
    assert!(rm_out.contains("security delete-generic-password -s 'Claudock-apikey-"));
    assert!(rm_out.contains("Config folder: '"));

    // Remove legacy and verify import-shell respects tombstone (does NOT re-import legacy).
    let rm_legacy = sb.run(&["profile", "remove", "legacy"], &[]);
    assert_eq!(rm_legacy.status.code(), Some(0));
    let fresh_dir = make_account_dir(sb.home.path(), "shell-fresh");
    fs::write(
        sb.home.path().join(".zshrc"),
        format!(
            "alias claude-legacy='CLAUDE_CONFIG_DIR={imported_dir} claude'\nalias claude-fresh='CLAUDE_CONFIG_DIR={fresh_dir} claude'\n"
        ),
    )
    .unwrap();
    let imp = sb.run(&["profile", "import-shell"], &[]);
    assert_eq!(imp.status.code(), Some(0));
    let after_imp = String::from_utf8(sb.run(&["profile", "list"], &[]).stdout).unwrap();
    assert!(!after_imp.contains("claude-legacy"));
    assert!(after_imp.contains("claude-fresh"));
}

#[test]
fn blackbox_secrets_stdin_only_tokens_and_console_switch() {
    let sb = CliSandbox::new();
    fs::set_permissions(sb.home.path(), fs::Permissions::from_mode(0o700)).unwrap();

    assert_eq!(
        sb.run(&["profile", "add", "sub"], &[]).status.code(),
        Some(0)
    );
    assert_eq!(
        sb.run(&["profile", "add", "org", "--console"], &[])
            .status
            .code(),
        Some(0)
    );

    // Argv secret rejection (never echoes secret!).
    let leaked_arg = "sk-ant-api03-MUST_NOT_ECHO_123";
    let bad1 = sb.run(&["profile", "add", leaked_arg], &[]);
    assert_eq!(bad1.status.code(), Some(2));
    assert!(!String::from_utf8_lossy(&bad1.stderr).contains(leaked_arg));

    let bad2 = sb.run(&["profile", "set-key", "org", leaked_arg], &[]);
    assert_eq!(bad2.status.code(), Some(2));
    assert!(!String::from_utf8_lossy(&bad2.stderr).contains(leaked_arg));

    let bad3 = sb.run(&["profile", "set-token", "sub", "sk-ant-oat01-nope"], &[]);
    assert_eq!(bad3.status.code(), Some(2));
    assert!(!String::from_utf8_lossy(&bad3.stderr).contains("sk-ant-oat01-nope"));

    // set-key switches consoleLogin -> apiKey and prints retained Console sign-in notice.
    let new_key = "sk-ant-api03-switched_key_456";
    let sw = sb.run_with_stdin(
        &["profile", "set-key", "org"],
        &[],
        Some(format!("{new_key}\n").as_bytes()),
    );
    assert_eq!(sw.status.code(), Some(0));
    let sw_out = String::from_utf8(sw.stdout).unwrap();
    assert!(sw_out.contains("now uses it instead of its Console account sign-in"));
    assert!(!sw_out.contains(new_key));

    // set-token -> profile tokens -> clear-token round-trip.
    let tok = "sk-ant-oat01-e2e_inference_token_777";
    let st = sb.run_with_stdin(
        &["profile", "set-token", "sub", "--expires", "2031-12-31"],
        &[],
        Some(format!("export CLAUDE_CODE_OAUTH_TOKEN=\"{tok}\"\n").as_bytes()),
    );
    assert_eq!(st.status.code(), Some(0));
    let st_out = String::from_utf8(st.stdout).unwrap();
    assert!(st_out.contains("2031-12-31T00:00:00Z"));
    assert!(!st_out.contains(tok));

    let toks = sb.run(&["profile", "tokens"], &[]);
    assert_eq!(toks.status.code(), Some(0));
    let toks_out = String::from_utf8(toks.stdout).unwrap();
    let toks_err = String::from_utf8(toks.stderr).unwrap();
    assert!(toks_out.contains("sub\tpasted-unverified\t2031-12-31T00:00:00Z\n"));
    assert!(toks_out.contains("org\tn/a\t-\n"));
    assert!(toks_err.contains("require-token: off"));
    assert!(!toks_out.contains(tok));

    let clr = sb.run(&["profile", "clear-token", "sub"], &[]);
    assert_eq!(clr.status.code(), Some(0));
    assert!(String::from_utf8_lossy(&clr.stdout).contains("Deleted the inference token"));

    let toks_after = sb.run(&["profile", "tokens"], &[]);
    assert!(String::from_utf8_lossy(&toks_after.stdout).contains("sub\tnone\t-\n"));
}

#[test]
fn blackbox_credit_usage_available_policy_and_shell_zsh_exec() {
    let sb = CliSandbox::new();
    fs::set_permissions(sb.home.path(), fs::Permissions::from_mode(0o700)).unwrap();

    // Set up consoleLogin (with orgName, no credit yet), apiKey (with credit), vertex (with credit).
    assert_eq!(
        sb.run(&["profile", "add", "orglogin", "--console"], &[])
            .status
            .code(),
        Some(0)
    );
    let key_out = sb.run_with_stdin(
        &["profile", "add", "console1", "--api-key"],
        &[],
        Some(b"sk-ant-api03-credit_key_123\n"),
    );
    assert_eq!(key_out.status.code(), Some(0));
    assert_eq!(
        sb.run(
            &[
                "profile",
                "add",
                "vx1",
                "--vertex",
                "--project",
                "my-gcp-project",
                "--region",
                "us-east5",
            ],
            &[],
        )
        .status
        .code(),
        Some(0)
    );

    // Write organizationName for orglogin so `usage` includes it in skip message.
    let list_out = String::from_utf8(sb.run(&["profile", "list"], &[]).stdout).unwrap();
    let org_dir = list_out
        .lines()
        .find(|l| l.starts_with("orglogin\t"))
        .unwrap()
        .split('\t')
        .nth(3)
        .unwrap();
    fs::write(
        Path::new(org_dir).join(".claude.json"),
        r#"{"oauthAccount":{"organizationName":"Acme\u202E Corp"}}"#,
    )
    .unwrap();

    // Set credit for console1 ($187.42) and vx1 ($50.00).
    let sc1 = sb.run(&["profile", "set-credit", "console1", "187.42"], &[]);
    assert_eq!(sc1.status.code(), Some(0));
    assert!(String::from_utf8_lossy(&sc1.stdout).contains("$187.42"));

    let sc2 = sb.run(&["profile", "set-credit", "vx1", "50"], &[]);
    assert_eq!(sc2.status.code(), Some(0));
    assert!(String::from_utf8_lossy(&sc2.stdout).contains("$50.00"));

    // Disable default subscription profile's discovery so usage only checks our profiles cleanly.
    let profiles_path = sb.claudock_dir().join("profiles.json");
    let mut reg: Value = serde_json::from_slice(&fs::read(&profiles_path).unwrap()).unwrap();
    for p in reg["profiles"].as_array_mut().unwrap() {
        if p["command"] == "claude" {
            p["configDirectory"] = json!("");
            p["discoveryNote"] = json!("Needs import");
        }
    }
    fs::write(&profiles_path, serde_json::to_vec_pretty(&reg).unwrap()).unwrap();

    // `usage` prints Console API and Vertex AI credit rows + org name for orglogin!
    let u = sb.run(&["usage"], &[]);
    assert_eq!(u.status.code(), Some(0));
    let u_out = String::from_utf8(u.stdout).unwrap();
    let u_err = String::from_utf8(u.stderr).unwrap();
    assert!(u_out.contains("console1\tConsole API\tCredit · $187.42 of $187.42 left\t0.00\t-\n"));
    assert!(u_out.contains("vx1\tVertex AI\tCredit · $50.00 of $50.00 left\t0.00\t-\n"));
    assert!(
        u_err.contains(
            "Console login · Acme Corp is billed per token and has no subscription limits"
        )
    );

    // `available` lists console1 & vx1 with Credit!
    let av = sb.run(&["available"], &[]);
    assert_eq!(av.status.code(), Some(0));
    let av_out = String::from_utf8(av.stdout).unwrap();
    assert!(av_out.contains("console1\tapi-key\tConsole API\t$187.42\tCredit\t-\n"));
    assert!(av_out.contains("vx1\tvertex\tVertex AI\t$50.00\tCredit\t-\n"));

    // `require-token on|off|status` plist round-trip preserving unrelated keys.
    let prefs_dir = sb.home.path().join("Library/Preferences");
    fs::create_dir_all(&prefs_dir).unwrap();
    let prefs_file = prefs_dir.join("io.github.claudeusage.ClaudeUsage.plist");
    fs::write(
        &prefs_file,
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<plist version=\"1.0\"><dict><key>otherKey</key><string>keepMe</string></dict></plist>\n",
    )
    .unwrap();
    assert_eq!(
        String::from_utf8(sb.run(&["require-token", "status"], &[]).stdout).unwrap(),
        "off\n"
    );
    assert_eq!(sb.run(&["require-token", "on"], &[]).status.code(), Some(0));
    assert_eq!(
        String::from_utf8(sb.run(&["require-token", "status"], &[]).stdout).unwrap(),
        "on\n"
    );
    assert!(fs::read_to_string(&prefs_file).unwrap().contains("keepMe"));
    assert_eq!(
        sb.run(&["require-token", "off"], &[]).status.code(),
        Some(0)
    );
    assert_eq!(
        String::from_utf8(sb.run(&["require-token", "status"], &[]).stdout).unwrap(),
        "off\n"
    );
    assert!(fs::read_to_string(&prefs_file).unwrap().contains("keepMe"));

    // `shell enable|status|profile-names|disable` + real zsh execution sourcing init.zsh!
    assert_eq!(
        String::from_utf8(sb.run(&["shell", "status"], &[]).stdout).unwrap(),
        "disabled\n"
    );
    assert_eq!(sb.run(&["shell", "enable"], &[]).status.code(), Some(0));
    assert_eq!(
        String::from_utf8(sb.run(&["shell", "status"], &[]).stdout).unwrap(),
        "enabled\n"
    );
    let pnames = sb.run(&["shell", "profile-names"], &[]);
    assert_eq!(pnames.status.code(), Some(0));
    let pnames_out = String::from_utf8(pnames.stdout).unwrap();
    assert!(pnames_out.starts_with("claudock-profile-names-v1\n"));
    assert!(pnames_out.contains("claude-console1\n"));
    assert!(pnames_out.contains("claude-vx1\n"));

    // Source the generated ~/.config/claudock/init.zsh in a real zsh and confirm functions exist!
    let zsh_check = Command::new("/bin/zsh")
        .args([
            "-f",
            "-c",
            "source \"$HOME/.config/claudock/init.zsh\" && typeset -f claudock claude-console1 claude-vx1",
        ])
        .env("HOME", sb.home.path())
        .output()
        .expect("run zsh");
    assert!(
        zsh_check.status.success(),
        "zsh check failed: {}",
        String::from_utf8_lossy(&zsh_check.stderr)
    );
    let zsh_out = String::from_utf8_lossy(&zsh_check.stdout);
    assert!(zsh_out.contains("claude-console1 ()"));
    assert!(zsh_out.contains("claude-vx1 ()"));

    assert_eq!(sb.run(&["shell", "disable"], &[]).status.code(), Some(0));
    assert_eq!(
        String::from_utf8(sb.run(&["shell", "status"], &[]).stdout).unwrap(),
        "disabled\n"
    );
}
