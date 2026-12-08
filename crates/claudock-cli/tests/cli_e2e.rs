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
        self.run_in_dir(self.home.path(), args, extra_env, stdin_bytes)
    }

    fn run_in_dir(
        &self,
        cwd: &Path,
        args: &[&str],
        extra_env: &[(&str, &str)],
        stdin_bytes: Option<&[u8]>,
    ) -> Output {
        use std::io::Write as _;
        use std::process::Stdio;
        let mut cmd = Command::new(cli_bin());
        cmd.args(args)
            .current_dir(cwd)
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
                            stream.set_nonblocking(false).ok();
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

    #[test]
    fn blackbox_usage_and_available_with_inference_tokens() {
        use claudock_core::{
            MintAccountIdentity, MintToken, MintTokenProvenance, MintTokenStore, Profile,
        };

        let sb = CliSandbox::new();
        let live_dir = make_account_dir(sb.home.path(), "live");
        let pasted_dir = make_account_dir(sb.home.path(), "pasted");
        let minted_dir = make_account_dir(sb.home.path(), "minted");
        let cached_dir = make_account_dir(sb.home.path(), "cachedtok");

        let acct_minted = Uuid::new_v4().to_string().to_lowercase();
        let org_minted = Uuid::new_v4().to_string().to_lowercase();
        fs::write(
            Path::new(&minted_dir).join(".claude.json"),
            serde_json::to_vec(&json!({
                "oauthAccount": {
                    "accountUuid": acct_minted,
                    "organizationUuid": org_minted
                }
            }))
            .unwrap(),
        )
        .unwrap();

        sb.write_profiles(
            &json!({
                "version": 4,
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
                        "command": "claude-live",
                        "configDirectory": live_dir,
                        "isVertex": false,
                        "managed": true,
                        "registryID": Uuid::new_v4().to_string().to_uppercase()
                    },
                    {
                        "command": "claude-pasted",
                        "configDirectory": pasted_dir,
                        "isVertex": false,
                        "managed": true,
                        "registryID": Uuid::new_v4().to_string().to_uppercase()
                    },
                    {
                        "command": "claude-minted",
                        "configDirectory": minted_dir,
                        "isVertex": false,
                        "managed": true,
                        "registryID": Uuid::new_v4().to_string().to_uppercase()
                    },
                    {
                        "command": "claude-cachedtok",
                        "configDirectory": cached_dir,
                        "isVertex": false,
                        "managed": true,
                        "registryID": Uuid::new_v4().to_string().to_uppercase()
                    }
                ]
            }),
            None,
        );

        let live_tok = "e2e-live-oauth-tok";
        let cached_tok = "e2e-cached-oauth-tok";
        let live_svc = service_name("claude-live", &live_dir);
        let minted_svc = service_name("claude-minted", &minted_dir);
        let cached_svc = service_name("claude-cachedtok", &cached_dir);

        let minted_profile = Profile::new("claude-minted", &minted_dir);
        let minted_inf_svc = MintTokenStore::service_name(&minted_profile);
        let minted_future = chrono::Utc::now() + chrono::Duration::days(300);
        let browser_mint = MintToken::new(
            "sk-ant-oat01-e2e_browser_minted_token".to_owned(),
            Some(minted_future),
            Some(MintAccountIdentity::new(&acct_minted, &org_minted).unwrap()),
            MintTokenProvenance::Browser,
        );
        let browser_mint_json =
            String::from_utf8(MintTokenStore::encode(&browser_mint).unwrap()).unwrap();

        // Seed live + cachedtok (valid initially so cache gets populated) + minted (expired OAuth + active browser token).
        sb.write_credentials_store(&json!({
            live_svc.clone(): serde_json::to_string(&json!({
                "claudeAiOauth": {
                    "accessToken": live_tok,
                    "refreshToken": "e2e-refresh-live",
                    "expiresAt": future_ms(),
                    "scopes": ["user:profile"],
                    "subscriptionType": "max",
                    "rateLimitTier": "default_claude_max_20x"
                }
            })).unwrap(),
            cached_svc.clone(): serde_json::to_string(&json!({
                "claudeAiOauth": {
                    "accessToken": cached_tok,
                    "refreshToken": "e2e-refresh-cached",
                    "expiresAt": future_ms(),
                    "scopes": ["user:profile"],
                    "subscriptionType": "pro"
                }
            })).unwrap(),
            minted_svc.clone(): serde_json::to_string(&json!({
                "claudeAiOauth": {
                    "accessToken": "e2e-minted-expired-oauth",
                    "refreshToken": "e2e-refresh-minted",
                    "expiresAt": expired_ms(),
                    "scopes": ["user:profile"],
                    "subscriptionType": "max",
                    "rateLimitTier": "default_claude_max_5x"
                }
            })).unwrap(),
            minted_inf_svc.clone(): browser_mint_json,
        }));

        // Save pasted-unverified inference tokens via CLI for `pasted` and `cachedtok`.
        let set_pasted = sb.run_with_stdin(
            &["profile", "set-token", "pasted"],
            &[],
            Some(b"sk-ant-oat01-e2e_pasted_unverified_tok_1\n"),
        );
        assert_eq!(set_pasted.status.code(), Some(0));
        let set_cached = sb.run_with_stdin(
            &[
                "profile",
                "set-token",
                "cachedtok",
                "--expires",
                "2031-12-31",
            ],
            &[],
            Some(b"sk-ant-oat01-e2e_pasted_unverified_tok_2\n"),
        );
        assert_eq!(set_cached.status.code(), Some(0));

        let mut token_map = HashMap::new();
        token_map.insert(live_tok.to_owned(), "live".to_owned());
        token_map.insert(cached_tok.to_owned(), "cachedtok".to_owned());
        let stub = StubServer::start(token_map);
        stub.set("live", 200, 25.0, 10.0, None);
        stub.set("cachedtok", 200, 40.0, 20.0, None);
        let env = [("CLAUDOCK_TEST_USAGE_ENDPOINT", stub.url.as_str())];

        // Seed cache for `cachedtok` while its OAuth token is still valid.
        let seed = sb.run(&["usage", "--fresh"], &env);
        assert_eq!(seed.status.code(), Some(0));

        // Now expire `cachedtok`'s OAuth login while keeping its saved inference token intact.
        let mut store_doc: Value =
            serde_json::from_slice(&fs::read(&sb.cred_store_path).unwrap()).unwrap();
        store_doc["items"][&cached_svc] = json!(
            serde_json::to_string(&json!({
                "claudeAiOauth": {
                    "accessToken": cached_tok,
                    "refreshToken": "e2e-refresh-cached",
                    "expiresAt": expired_ms(),
                    "scopes": ["user:profile"],
                    "subscriptionType": "pro"
                }
            }))
            .unwrap()
        );
        fs::write(
            &sb.cred_store_path,
            serde_json::to_vec_pretty(&store_doc).unwrap(),
        )
        .unwrap();

        // 1. `claudock usage --fresh` exits 0 with calm stderr notes for pasted, minted, and cachedtok.
        let usage = sb.run(&["usage", "--fresh"], &env);
        assert_eq!(
            usage.status.code(),
            Some(0),
            "stderr={}",
            String::from_utf8_lossy(&usage.stderr)
        );
        let usage_out = String::from_utf8(usage.stdout).unwrap();
        let usage_err = String::from_utf8(usage.stderr).unwrap();
        assert!(usage_out.contains("live\tMax 20×\t5-hour session\t25.00\t2031-03-04T05:06:07Z\n"));
        assert!(
            usage_out.contains("cachedtok\tPro\t5-hour session\t40.00\t2031-03-04T05:06:07Z\n")
        );
        assert!(usage_err.contains(
            "claudock: pasted: inference token active (usable with claudock run); sign in to monitor subscription quota."
        ));
        assert!(usage_err.contains(
            "claudock: minted: inference token active (usable with claudock run); sign in to monitor subscription quota."
        ));
        assert!(usage_err.contains(
            "claudock: cachedtok: inference token active; sign in to refresh quota; showing reading from "
        ));

        // 2. `claudock usage --fresh --json` exits 0 and includes `"hasInferenceToken": true` on token-only rows.
        let usage_json = sb.run(&["usage", "--fresh", "--json"], &env);
        assert_eq!(usage_json.status.code(), Some(0));
        let parsed: Value = serde_json::from_slice(&usage_json.stdout).unwrap();
        let rows = parsed["profiles"].as_array().unwrap();
        let find_row = |name: &str| {
            rows.iter()
                .find(|r| r["profile"] == name)
                .unwrap_or_else(|| panic!("missing row {name}"))
        };
        assert_eq!(find_row("pasted")["hasInferenceToken"], true);
        assert_eq!(find_row("pasted")["status"], "skipped");
        assert_eq!(find_row("minted")["hasInferenceToken"], true);
        assert_eq!(find_row("minted")["status"], "skipped");
        assert_eq!(find_row("cachedtok")["hasInferenceToken"], true);
        assert_eq!(find_row("cachedtok")["status"], "cached");
        assert!(find_row("live").get("hasInferenceToken").is_none());

        // 3. `claudock available --fresh` lists only `live` and emits calm notes for token-only profiles.
        let avail = sb.run(&["available", "--fresh"], &env);
        assert_eq!(avail.status.code(), Some(0));
        let avail_out = String::from_utf8(avail.stdout).unwrap();
        let avail_err = String::from_utf8(avail.stderr).unwrap();
        assert_eq!(
            avail_out,
            concat!(
                "PROFILE\tKIND\tPLAN\tLEFT\tTIGHTEST_LIMIT\tRESETS_UTC\n",
                "live\tsubscription\tMax 20×\t75.00%\t5-hour session\t2031-03-04T05:06:07Z\n"
            )
        );
        for who in ["pasted", "minted", "cachedtok"] {
            assert!(
                avail_err.contains(&format!(
                    "claudock: {who}: not listed; inference token active (usable with claudock run), no live subscription quota to compare."
                )),
                "missing available note for {who}; stderr={avail_err}"
            );
        }

        // 4. Expired inference token and account-mismatched token MUST still fail with exit 1!
        let set_expired = sb.run_with_stdin(
            &["profile", "set-token", "pasted", "--expires", "2020-01-01"],
            &[],
            Some(b"sk-ant-oat01-e2e_expired_tok_3\n"),
        );
        assert_eq!(set_expired.status.code(), Some(0));
        // Break account identity match for `minted`.
        fs::write(
            Path::new(&minted_dir).join(".claude.json"),
            serde_json::to_vec(&json!({
                "oauthAccount": {
                    "accountUuid": Uuid::new_v4().to_string().to_lowercase(),
                    "organizationUuid": org_minted
                }
            }))
            .unwrap(),
        )
        .unwrap();

        let broken = sb.run(&["usage", "--fresh"], &env);
        assert_eq!(broken.status.code(), Some(1));
        let broken_err = String::from_utf8(broken.stderr).unwrap();
        assert!(broken_err.contains("claudock: pasted: Sign in to this Claude profile"));
        assert!(broken_err.contains("claudock: minted: Access token expired."));
        assert!(!broken_err.contains("claudock: pasted: inference token active"));
        assert!(!broken_err.contains("claudock: minted: inference token active"));

        let broken_json = sb.run(&["usage", "--fresh", "--json"], &env);
        assert_eq!(broken_json.status.code(), Some(1));
        let broken_parsed: Value = serde_json::from_slice(&broken_json.stdout).unwrap();
        let broken_rows = broken_parsed["profiles"].as_array().unwrap();
        let find_broken = |name: &str| broken_rows.iter().find(|r| r["profile"] == name).unwrap();
        assert_eq!(find_broken("pasted")["status"], "failed");
        assert!(find_broken("pasted").get("hasInferenceToken").is_none());
        assert_eq!(find_broken("minted")["status"], "failed");
        assert!(find_broken("minted").get("hasInferenceToken").is_none());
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

// ---------------------------------------------------------------------------
// Phase 2B Black-box Launch, OTLP Capture, Endpoint Safety & Swap E2E Tests
// ---------------------------------------------------------------------------

const FAKE_CLAUDE_PY: &str = r#"#!/usr/bin/env python3
import http.client
import json
import os
import socket
import sys
import time
import urllib.parse

record_path = os.environ.get("FAKE_RECORD")
state = {
    "program": os.path.basename(sys.argv[0]),
    "argv": sys.argv[1:],
    "cwd": os.getcwd(),
    "env": dict(os.environ),
    "otlp_statuses": [],
}

if os.environ.get("FAKE_CONSOLE_SIGN_IN") == "1":
    cfg = os.environ["CLAUDE_CONFIG_DIR"]
    cred_path = os.path.join(cfg, ".credentials.json")
    with open(cred_path, "w") as f:
        json.dump({"apiKey": "sk-ant-api03-console_login_generated_key_999"}, f)
    os.chmod(cred_path, 0o600)

otlp_plan_raw = os.environ.get("FAKE_OTLP_PLAN")
if otlp_plan_raw:
    plan = json.loads(otlp_plan_raw)
    endpoint = os.environ.get("OTEL_EXPORTER_OTLP_LOGS_ENDPOINT", "")
    parsed = urllib.parse.urlsplit(endpoint)
    host = parsed.hostname
    port = parsed.port
    path = parsed.path

    def make_payload(session_id, seq, cost_usd):
        now_ts = time.strftime("%Y-%m-%dT%H:%M:%S.000Z", time.gmtime(time.time() + 1))
        return json.dumps({
            "resourceLogs": [{
                "scopeLogs": [{
                    "logRecords": [{
                        "body": {"stringValue": "claude_code.api_request"},
                        "attributes": [
                            {"key": "event.name", "value": {"stringValue": "api_request"}},
                            {"key": "session.id", "value": {"stringValue": session_id}},
                            {"key": "event.sequence", "value": {"intValue": seq}},
                            {"key": "event.timestamp", "value": {"stringValue": now_ts}},
                            {"key": "cost_usd", "value": {"doubleValue": cost_usd}},
                            {"key": "model", "value": {"stringValue": "claude-sonnet-5-5"}},
                        ],
                    }]
                }]
            }]
        }).encode("utf-8")

    # 1. Standard Content-Length POST
    if "cl_cost" in plan:
        body = make_payload(plan["session"], 1, plan["cl_cost"])
        conn = http.client.HTTPConnection(host, port, timeout=10)
        conn.request("POST", path, body=body, headers={"Content-Type": "application/json"})
        resp = conn.getresponse()
        resp.read()
        state["otlp_statuses"].append(["cl", resp.status])
        conn.close()

    # 2. Chunked Transfer-Encoding POST
    if "chunked_cost" in plan:
        body = make_payload(plan["session"], 2, plan["chunked_cost"])
        mid = len(body) // 2
        p1, p2 = body[:mid], body[mid:]
        raw = (
            f"POST {path} HTTP/1.1\r\n"
            f"Host: 127.0.0.1:{port}\r\n"
            f"Content-Type: application/json\r\n"
            f"Transfer-Encoding: chunked\r\n"
            f"Connection: close\r\n\r\n"
            f"{len(p1):x}\r\n"
        ).encode("ascii") + p1 + f"\r\n{len(p2):x}\r\n".encode("ascii") + p2 + b"\r\n0\r\n\r\n"
        with socket.create_connection((host, port), timeout=10) as s:
            s.sendall(raw)
            resp_bytes = b""
            while True:
                chunk = s.recv(4096)
                if not chunk:
                    break
                resp_bytes += chunk
        status_code = int(resp_bytes.split(b" ", 2)[1])
        state["otlp_statuses"].append(["chunked", status_code])

    # 3. Negative test: Origin header must be rejected (404) and NOT recorded
    if plan.get("test_origin_reject"):
        body = make_payload(plan["session"], 3, 99.0)
        conn = http.client.HTTPConnection(host, port, timeout=10)
        conn.request(
            "POST",
            path,
            body=body,
            headers={"Content-Type": "application/json", "Origin": "https://evil.example"},
        )
        resp = conn.getresponse()
        resp.read()
        state["otlp_statuses"].append(["origin", resp.status])
        conn.close()

    # 4. Negative test: wrong path must be rejected (404) and NOT recorded
    if plan.get("test_wrong_path"):
        body = make_payload(plan["session"], 4, 88.0)
        conn = http.client.HTTPConnection(host, port, timeout=10)
        conn.request("POST", "/wrong/v1/logs", body=body, headers={"Content-Type": "application/json"})
        resp = conn.getresponse()
        resp.read()
        state["otlp_statuses"].append(["wrong_path", resp.status])
        conn.close()

    # 5. Optional .claude.json write for session-total shortfall reconciliation
    if "reconcile_last_cost" in plan:
        cfg = os.environ["CLAUDE_CONFIG_DIR"]
        cj_path = os.path.join(cfg, ".claude.json")
        current = {}
        if os.path.exists(cj_path):
            with open(cj_path) as f:
                current = json.load(f)
        current.setdefault("projects", {})[os.getcwd()] = {
            "lastSessionId": plan["session"],
            "lastCost": plan["reconcile_last_cost"],
            "lastStartTime": int(time.time() * 1000),
            "lastDuration": 500,
        }
        with open(cj_path, "w") as f:
            json.dump(current, f)

if record_path:
    with open(record_path, "w") as f:
        json.dump(state, f)

sys.exit(int(os.environ.get("FAKE_EXIT_CODE", "0")))
"#;

fn install_fake_vendors(dir: &Path) -> PathBuf {
    let bin = dir.join("fake-bin");
    fs::create_dir_all(&bin).unwrap();
    for name in ["claude", "codex"] {
        let script = bin.join(name);
        fs::write(&script, FAKE_CLAUDE_PY).unwrap();
        fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();
    }
    bin
}

fn read_json_file(path: &Path) -> Value {
    serde_json::from_slice(&fs::read(path).expect("read json record")).expect("parse json record")
}

fn profile_entry(sb: &CliSandbox, command: &str) -> Value {
    let reg: Value =
        serde_json::from_slice(&fs::read(sb.claudock_dir().join("profiles.json")).unwrap())
            .unwrap();
    reg["profiles"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["command"] == command)
        .cloned()
        .expect("profile entry")
}

#[test]
fn blackbox_run_launch_bound_subscription_policy_and_codex() {
    let sb = CliSandbox::new();
    let work = sb.home.path().join("workspace");
    fs::create_dir_all(&work).unwrap();
    let fake_bin = install_fake_vendors(sb.home.path());
    let path_env = format!("{}:/usr/bin:/bin", fake_bin.display());
    let record_file = sb.home.path().join("record.json");
    let record_str = record_file.to_string_lossy().into_owned();

    assert_eq!(
        sb.run(&["profile", "add", "alpha"], &[]).status.code(),
        Some(0)
    );
    assert_eq!(
        sb.run(&["profile", "add", "studio", "--codex"], &[])
            .status
            .code(),
        Some(0)
    );
    let alpha = profile_entry(&sb, "claude-alpha");
    let alpha_dir = alpha["configDirectory"].as_str().unwrap().to_owned();
    let alpha_id = alpha["registryID"].as_str().unwrap().to_owned();
    let alpha_svc = claudock_core::profile::service_name("claude-alpha", &alpha_dir);

    // 1. Subscription launch clears conflicting env vars, sets CLAUDE_CONFIG_DIR, forwards literal argv.
    let hostile_env = [
        ("PATH", path_env.as_str()),
        ("FAKE_RECORD", record_str.as_str()),
        ("KEEP_UNRELATED", "preserved"),
        ("ANTHROPIC_API_KEY", "sk-ant-api03-leaked"),
        ("ANTHROPIC_AUTH_TOKEN", "leaked-bearer"),
        ("CLAUDE_CODE_OAUTH_TOKEN", "leaked-oauth"),
        ("CLAUDE_CONFIG_DIR", "/wrong/dir"),
        ("CLAUDE_CODE_USE_BEDROCK", "1"),
        ("CLAUDE_CODE_USE_GATEWAY", "1"),
        ("ANTHROPIC_MODEL", "wrong-model"),
        ("CLAUDE_CODE_SUBAGENT_MODEL", "wrong-sub"),
        ("CLAUDECODE", "1"),
        ("OPENAI_API_KEY", "sk-openai-leaked"),
        ("CODEX_HOME", "/wrong/codex"),
        ("GOOGLE_APPLICATION_CREDENTIALS", "/wrong/adc.json"),
    ];
    let r1 = sb.run_in_dir(
        &work,
        &[
            "run",
            "alpha",
            "--",
            "-p",
            "a b",
            "quote'word",
            "$(touch NOPE)",
            "; echo bad",
        ],
        &hostile_env,
        None,
    );
    assert_eq!(
        r1.status.code(),
        Some(0),
        "stderr={}",
        String::from_utf8_lossy(&r1.stderr)
    );
    let rec1 = read_json_file(&record_file);
    assert_eq!(rec1["program"], "claude");
    assert_eq!(
        rec1["argv"],
        json!(["-p", "a b", "quote'word", "$(touch NOPE)", "; echo bad"])
    );
    assert_eq!(rec1["env"]["CLAUDE_CONFIG_DIR"], alpha_dir);
    assert_eq!(rec1["env"]["KEEP_UNRELATED"], "preserved");
    for cleared in [
        "ANTHROPIC_API_KEY",
        "ANTHROPIC_AUTH_TOKEN",
        "CLAUDE_CODE_OAUTH_TOKEN",
        "CLAUDE_CODE_USE_BEDROCK",
        "CLAUDE_CODE_USE_GATEWAY",
        "ANTHROPIC_MODEL",
        "CLAUDE_CODE_SUBAGENT_MODEL",
        "CLAUDECODE",
        "OPENAI_API_KEY",
        "CODEX_HOME",
        "GOOGLE_APPLICATION_CREDENTIALS",
    ] {
        assert!(
            rec1["env"].get(cleared).is_none(),
            "env var {cleared} should be cleared"
        );
    }

    // 2. Default `claude` profile leaves CLAUDE_CONFIG_DIR unset.
    let _ = fs::remove_file(&record_file);
    let r_def = sb.run_in_dir(
        &work,
        &["run", "default", "--", "-p", "hi"],
        &hostile_env,
        None,
    );
    assert_eq!(r_def.status.code(), Some(0));
    let rec_def = read_json_file(&record_file);
    assert!(rec_def["env"].get("CLAUDE_CONFIG_DIR").is_none());

    // 3. `require-token` policy enforcement: missing, valid pasted, expired pasted, expired browser, account mismatch!
    assert_eq!(sb.run(&["require-token", "on"], &[]).status.code(), Some(0));
    let _ = fs::remove_file(&record_file);
    let r_missing = sb.run_in_dir(&work, &["run", "alpha"], &hostile_env, None);
    assert_eq!(r_missing.status.code(), Some(1));
    assert!(!record_file.exists());
    assert!(String::from_utf8_lossy(&r_missing.stderr).contains("requires one"));

    // `setup-token` & `profile login` & `launch-bound ... login` bypass require-token!
    let r_setup = sb.run_in_dir(
        &work,
        &["profile", "setup-token", "alpha"],
        &hostile_env,
        None,
    );
    assert_eq!(r_setup.status.code(), Some(0));
    assert_eq!(read_json_file(&record_file)["argv"], json!(["setup-token"]));

    let _ = fs::remove_file(&record_file);
    let r_run_setup = sb.run_in_dir(
        &work,
        &["run", "alpha", "--", "setup-token"],
        &hostile_env,
        None,
    );
    assert_eq!(r_run_setup.status.code(), Some(0));
    assert_eq!(read_json_file(&record_file)["argv"], json!(["setup-token"]));

    let _ = fs::remove_file(&record_file);
    let r_login = sb.run_in_dir(&work, &["profile", "login", "alpha"], &hostile_env, None);
    assert_eq!(r_login.status.code(), Some(0));
    assert_eq!(
        read_json_file(&record_file)["argv"],
        json!(["auth", "login", "--claudeai"])
    );

    let _ = fs::remove_file(&record_file);
    let r_bound_login = sb.run_in_dir(
        &work,
        &["launch-bound", &alpha_id, &alpha_svc, "login", "--"],
        &hostile_env,
        None,
    );
    assert_eq!(r_bound_login.status.code(), Some(0));
    assert_eq!(
        read_json_file(&record_file)["argv"],
        json!(["auth", "login", "--claudeai"])
    );

    // Mismatched service name in `launch-bound` exits 2 and starts nothing.
    let _ = fs::remove_file(&record_file);
    let r_bound_bad = sb.run_in_dir(
        &work,
        &[
            "launch-bound",
            &alpha_id,
            "Claude Code-credentials-00000000",
            "run",
            "--",
        ],
        &hostile_env,
        None,
    );
    assert_eq!(r_bound_bad.status.code(), Some(2));
    assert!(!record_file.exists());

    // Valid pasted token works with require-token ON and injects CLAUDE_CODE_OAUTH_TOKEN.
    let valid_tok = "sk-ant-oat01-e2e_valid_inference_token_123";
    let set_tok = sb.run_with_stdin(
        &["profile", "set-token", "alpha", "--expires", "2099-01-01"],
        &[],
        Some(valid_tok.as_bytes()),
    );
    assert_eq!(set_tok.status.code(), Some(0));
    let _ = fs::remove_file(&record_file);
    let r_bound_run = sb.run_in_dir(
        &work,
        &[
            "launch-bound",
            &alpha_id,
            &alpha_svc,
            "run",
            "--",
            "-p",
            "bound",
        ],
        &hostile_env,
        None,
    );
    assert_eq!(r_bound_run.status.code(), Some(0));
    let rec_tok = read_json_file(&record_file);
    assert_eq!(rec_tok["env"]["CLAUDE_CODE_OAUTH_TOKEN"], valid_tok);
    assert_eq!(rec_tok["argv"], json!(["-p", "bound"]));

    // Expired pasted token is refused BOTH when require-token is ON and when OFF!
    assert_eq!(
        sb.run_with_stdin(
            &["profile", "set-token", "alpha", "--expires", "2020-01-01"],
            &[],
            Some(valid_tok.as_bytes()),
        )
        .status
        .code(),
        Some(0)
    );
    let _ = fs::remove_file(&record_file);
    let r_exp_on = sb.run_in_dir(&work, &["run", "alpha"], &hostile_env, None);
    assert_eq!(r_exp_on.status.code(), Some(1));
    assert!(!record_file.exists());
    assert!(String::from_utf8_lossy(&r_exp_on.stderr).contains("requires one"));

    assert_eq!(
        sb.run(&["require-token", "off"], &[]).status.code(),
        Some(0)
    );
    let r_exp_off = sb.run_in_dir(&work, &["run", "alpha"], &hostile_env, None);
    assert_eq!(r_exp_off.status.code(), Some(1));
    assert!(!record_file.exists());
    assert!(String::from_utf8_lossy(&r_exp_off.stderr).contains("has expired"));

    // Expired browser token: falls back when require-token OFF, refused when ON.
    let acct_a = "11111111-1111-4111-8111-111111111111";
    let org_a = "22222222-2222-4222-8222-222222222222";
    let acct_b = "33333333-3333-4333-8333-333333333333";
    fs::write(
        Path::new(&alpha_dir).join(".claude.json"),
        json!({"oauthAccount": {"accountUuid": acct_a, "organizationUuid": org_a}}).to_string(),
    )
    .unwrap();
    let inf_svc = claudock_core::profile::namespaced_service(
        "Claudock-inference-",
        "claude-alpha",
        &alpha_dir,
    );
    let expired_browser_payload = json!({
        "version": 2,
        "accessToken": "browser-tok-expired",
        "expiresAt": 1_500_000_000.0,
        "provenance": "browser",
        "identity": {"accountUUID": acct_a, "organizationUUID": org_a},
    })
    .to_string();
    fs::write(
        &sb.cred_store_path,
        serde_json::to_vec_pretty(
            &json!({"version": 1, "items": {&inf_svc: expired_browser_payload}}),
        )
        .unwrap(),
    )
    .unwrap();
    fs::set_permissions(&sb.cred_store_path, fs::Permissions::from_mode(0o600)).unwrap();

    let _ = fs::remove_file(&record_file);
    let r_br_off = sb.run_in_dir(&work, &["run", "alpha"], &hostile_env, None);
    assert_eq!(r_br_off.status.code(), Some(0));
    assert!(
        read_json_file(&record_file)["env"]
            .get("CLAUDE_CODE_OAUTH_TOKEN")
            .is_none(),
        "expired browser token falls back to profile login when require-token is off"
    );

    assert_eq!(sb.run(&["require-token", "on"], &[]).status.code(), Some(0));
    let _ = fs::remove_file(&record_file);
    let r_br_on = sb.run_in_dir(&work, &["run", "alpha"], &hostile_env, None);
    assert_eq!(r_br_on.status.code(), Some(1));
    assert!(!record_file.exists());

    // Account mismatch: token bound to acct_b while .claude.json has acct_a.
    let mismatch_payload = json!({
        "version": 2,
        "accessToken": "browser-tok-other",
        "expiresAt": 4_100_000_000.0,
        "provenance": "browser",
        "identity": {"accountUUID": acct_b, "organizationUUID": org_a},
    })
    .to_string();
    fs::write(
        &sb.cred_store_path,
        serde_json::to_vec_pretty(&json!({"version": 1, "items": {&inf_svc: mismatch_payload}}))
            .unwrap(),
    )
    .unwrap();
    let r_mm_on = sb.run_in_dir(&work, &["run", "alpha"], &hostile_env, None);
    assert_eq!(r_mm_on.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&r_mm_on.stderr).contains("requires one"));

    assert_eq!(
        sb.run(&["require-token", "off"], &[]).status.code(),
        Some(0)
    );
    let r_mm_off = sb.run_in_dir(&work, &["run", "alpha"], &hostile_env, None);
    assert_eq!(r_mm_off.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&r_mm_off.stderr).contains("belongs to a different account"));

    // 4. Codex launch sets CODEX_HOME and forwards literal args to fake `codex`.
    let codex_reg: Value =
        serde_json::from_slice(&fs::read(sb.claudock_dir().join("codex-profiles.json")).unwrap())
            .unwrap();
    let studio_dir = codex_reg["profiles"][0]["configDirectory"]
        .as_str()
        .unwrap()
        .to_owned();
    let _ = fs::remove_file(&record_file);
    let r_codex = sb.run_in_dir(
        &work,
        &["run", "studio", "--", "--flag", "hello world"],
        &hostile_env,
        None,
    );
    assert_eq!(r_codex.status.code(), Some(0));
    let rec_codex = read_json_file(&record_file);
    assert_eq!(rec_codex["program"], "codex");
    assert_eq!(rec_codex["argv"], json!(["--flag", "hello world"]));
    assert_eq!(rec_codex["env"]["CODEX_HOME"], studio_dir);
    assert!(rec_codex["env"].get("CLAUDE_CONFIG_DIR").is_none());
    assert!(rec_codex["env"].get("OPENAI_API_KEY").is_none());
}

#[test]
fn blackbox_run_console_vertex_otlp_capture_and_console_switch() {
    let sb = CliSandbox::new();
    let work = sb.home.path().join("workspace");
    fs::create_dir_all(&work).unwrap();
    let fake_bin = install_fake_vendors(sb.home.path());
    let path_env = format!("{}:/usr/bin:/bin", fake_bin.display());
    let record_file = sb.home.path().join("record.json");
    let record_str = record_file.to_string_lossy().into_owned();
    let adc_file = sb.home.path().join("gcp-adc.json");
    fs::write(&adc_file, r#"{"type":"authorized_user"}"#).unwrap();

    // Add API-key (`billing`), Console-login (`sandbox`), and Vertex (`cloud`).
    let api_key = "sk-ant-api03-e2e_billing_secret_key_777";
    assert_eq!(
        sb.run_with_stdin(
            &["profile", "add", "billing", "--api-key"],
            &[],
            Some(api_key.as_bytes()),
        )
        .status
        .code(),
        Some(0)
    );
    assert_eq!(
        sb.run(&["profile", "add", "sandbox", "--console"], &[])
            .status
            .code(),
        Some(0)
    );
    assert_eq!(
        sb.run(
            &[
                "profile",
                "add",
                "cloud",
                "--vertex",
                "--project",
                "example-project",
                "--region",
                "us-east5",
                "--adc",
                adc_file.to_str().unwrap(),
            ],
            &[],
        )
        .status
        .code(),
        Some(0)
    );

    // Disable default subscription profile so `usage` checks only our credit profiles cleanly.
    let profiles_path = sb.claudock_dir().join("profiles.json");
    let mut reg: Value = serde_json::from_slice(&fs::read(&profiles_path).unwrap()).unwrap();
    for p in reg["profiles"].as_array_mut().unwrap() {
        if p["command"] == "claude" {
            p["configDirectory"] = json!("");
            p["discoveryNote"] = json!("Needs import");
        }
    }
    fs::write(&profiles_path, serde_json::to_vec_pretty(&reg).unwrap()).unwrap();

    // Set balances: billing $200, sandbox $100, cloud $50.
    assert_eq!(
        sb.run(&["profile", "set-credit", "billing", "200"], &[])
            .status
            .code(),
        Some(0)
    );
    assert_eq!(
        sb.run(&["profile", "set-credit", "sandbox", "100"], &[])
            .status
            .code(),
        Some(0)
    );
    assert_eq!(
        sb.run(&["profile", "set-credit", "cloud", "50"], &[])
            .status
            .code(),
        Some(0)
    );

    // 1. API-key launch: real OTLP Content-Length ($1.25) + chunked ($0.50) + Origin 404 + wrong-path 404.
    let billing_plan = json!({
        "session": Uuid::new_v4().to_string(),
        "cl_cost": 1.25,
        "chunked_cost": 0.50,
        "test_origin_reject": true,
        "test_wrong_path": true,
    })
    .to_string();
    let r_bill = sb.run_in_dir(
        &work,
        &["run", "billing", "--", "-p", "cost-test"],
        &[
            ("PATH", path_env.as_str()),
            ("FAKE_RECORD", record_str.as_str()),
            ("FAKE_OTLP_PLAN", billing_plan.as_str()),
        ],
        None,
    );
    assert_eq!(
        r_bill.status.code(),
        Some(0),
        "stderr={}",
        String::from_utf8_lossy(&r_bill.stderr)
    );
    let rec_bill = read_json_file(&record_file);
    assert_eq!(rec_bill["env"]["ANTHROPIC_API_KEY"], api_key);
    assert_eq!(rec_bill["env"]["CLAUDE_CODE_ENABLE_TELEMETRY"], "1");
    assert_eq!(rec_bill["env"]["OTEL_LOGS_EXPORTER"], "otlp");
    assert_eq!(
        rec_bill["otlp_statuses"],
        json!([
            ["cl", 200],
            ["chunked", 200],
            ["origin", 404],
            ["wrong_path", 404]
        ])
    );

    // Child exit code propagation works (exit 42).
    let r_exit42 = sb.run_in_dir(
        &work,
        &["run", "billing"],
        &[("PATH", path_env.as_str()), ("FAKE_EXIT_CODE", "42")],
        None,
    );
    assert_eq!(r_exit42.status.code(), Some(42));

    // 2. Console-login profile: refused before sign-in; succeeds after sign-in + records $2.50 OTLP spend!
    let r_unauth = sb.run_in_dir(
        &work,
        &["run", "sandbox"],
        &[("PATH", path_env.as_str())],
        None,
    );
    assert_eq!(r_unauth.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&r_unauth.stderr).contains("not signed in"));

    let sandbox_dir = profile_entry(&sb, "claude-sandbox")["configDirectory"]
        .as_str()
        .unwrap()
        .to_owned();
    let sandbox_cred = Path::new(&sandbox_dir).join(".credentials.json");
    fs::write(
        &sandbox_cred,
        r#"{"apiKey":"sk-ant-api03-console_signed_in_123"}"#,
    )
    .unwrap();
    fs::set_permissions(&sandbox_cred, fs::Permissions::from_mode(0o600)).unwrap();

    let sandbox_plan = json!({
        "session": Uuid::new_v4().to_string(),
        "cl_cost": 2.50,
        "reconcile_last_cost": 3.00,
    })
    .to_string();
    let r_sandbox = sb.run_in_dir(
        &work,
        &["run", "sandbox"],
        &[
            ("PATH", path_env.as_str()),
            ("FAKE_RECORD", record_str.as_str()),
            ("FAKE_OTLP_PLAN", sandbox_plan.as_str()),
        ],
        None,
    );
    assert_eq!(r_sandbox.status.code(), Some(0));
    assert!(
        read_json_file(&record_file)["env"]
            .get("ANTHROPIC_API_KEY")
            .is_none(),
        "consoleLogin lets Claude Code read its own Console key"
    );

    // 3. Vertex profile: sets Vertex env + ADC + captures $3.00 OTLP spend!
    let cloud_plan = json!({
        "session": Uuid::new_v4().to_string(),
        "cl_cost": 3.00,
    })
    .to_string();
    let r_cloud = sb.run_in_dir(
        &work,
        &["run", "cloud"],
        &[
            ("PATH", path_env.as_str()),
            ("FAKE_RECORD", record_str.as_str()),
            ("FAKE_OTLP_PLAN", cloud_plan.as_str()),
        ],
        None,
    );
    assert_eq!(r_cloud.status.code(), Some(0));
    let rec_cloud = read_json_file(&record_file);
    assert_eq!(rec_cloud["env"]["CLAUDE_CODE_USE_VERTEX"], "1");
    assert_eq!(
        rec_cloud["env"]["ANTHROPIC_VERTEX_PROJECT_ID"],
        "example-project"
    );
    assert_eq!(rec_cloud["env"]["CLOUD_ML_REGION"], "us-east5");
    assert_eq!(
        rec_cloud["env"]["GOOGLE_APPLICATION_CREDENTIALS"],
        adc_file.to_str().unwrap()
    );

    // Verify `api-credit.json` and `claudock usage` reflect exact balances!
    let ledger: Value =
        serde_json::from_slice(&fs::read(sb.claudock_dir().join("api-credit.json")).unwrap())
            .unwrap();
    let billing_id = profile_entry(&sb, "claude-billing")["registryID"]
        .as_str()
        .unwrap()
        .to_owned();
    assert_eq!(
        ledger["profiles"][&billing_id]["requests"]
            .as_array()
            .unwrap()
            .len(),
        2,
        "only the two valid OTLP POSTs (not Origin or wrong-path) must be recorded"
    );

    let usage = sb.run(&["usage"], &[]);
    assert_eq!(usage.status.code(), Some(0));
    let u_out = String::from_utf8(usage.stdout).unwrap();
    assert!(
        u_out.contains("billing\tConsole API\tCredit · $198.25 of $200.00 left\t0.88\t-\n"),
        "usage={u_out}"
    );
    assert!(
        u_out.contains("sandbox\tConsole API\tCredit · $97.00 of $100.00 left\t3.00\t-\n"),
        "usage={u_out}"
    );
    assert!(
        u_out.contains("cloud\tVertex AI\tCredit · $47.00 of $50.00 left\t6.00\t-\n"),
        "usage={u_out}"
    );

    // 4. `profile login billing --console`: keeps apiKey on non-zero exit & missing sign-in, switches on 0 + sign-in!
    let sw_fail = sb.run_in_dir(
        &work,
        &["profile", "login", "billing", "--console"],
        &[("PATH", path_env.as_str()), ("FAKE_EXIT_CODE", "1")],
        None,
    );
    assert_eq!(sw_fail.status.code(), Some(1));
    assert_eq!(profile_entry(&sb, "claude-billing")["authKind"], "apiKey");

    let sw_nosignin = sb.run_in_dir(
        &work,
        &["profile", "login", "billing", "--console"],
        &[("PATH", path_env.as_str()), ("FAKE_EXIT_CODE", "0")],
        None,
    );
    assert_eq!(sw_nosignin.status.code(), Some(1));
    assert_eq!(profile_entry(&sb, "claude-billing")["authKind"], "apiKey");

    let sw_ok = sb.run_in_dir(
        &work,
        &["profile", "login", "billing", "--console"],
        &[("PATH", path_env.as_str()), ("FAKE_CONSOLE_SIGN_IN", "1")],
        None,
    );
    assert_eq!(
        sw_ok.status.code(),
        Some(0),
        "stderr={}",
        String::from_utf8_lossy(&sw_ok.stderr)
    );
    let sw_out = String::from_utf8(sw_ok.stdout).unwrap();
    assert!(sw_out.contains("now uses its Anthropic Console account sign-in"));
    assert!(sw_out.contains("security delete-generic-password -s Claudock-apikey-"));
    assert_eq!(
        profile_entry(&sb, "claude-billing")["authKind"],
        "consoleLogin"
    );
}

#[test]
fn blackbox_run_endpoint_safety_and_cross_provider_resume() {
    let sb = CliSandbox::new();
    let work = sb.home.path().join("workspace");
    fs::create_dir_all(&work).unwrap();
    let fake_bin = install_fake_vendors(sb.home.path());
    let path_env = format!("{}:/usr/bin:/bin", fake_bin.display());
    let record_file = sb.home.path().join("record.json");
    let record_str = record_file.to_string_lossy().into_owned();

    let ep_key = "ep-live-secret-token-456";
    let add_ep = sb.run_with_stdin(
        &[
            "profile",
            "add",
            "sandbox",
            "--endpoint",
            "https://api.example.test/anthropic",
            "--model",
            "custom-flash",
            "--behaves-as",
            "claude-sonnet-4-6",
        ],
        &[],
        Some(ep_key.as_bytes()),
    );
    assert_eq!(add_ep.status.code(), Some(0));

    // 1. Valid endpoint launch injects `--settings <JSON>` (no key!) with `behavesAs`, sets env, removes OTEL_*.
    let env_vars = [
        ("PATH", path_env.as_str()),
        ("FAKE_RECORD", record_str.as_str()),
        ("OTEL_EXPORTER_OTLP_ENDPOINT", "https://otel.invalid"),
        ("CLAUDE_CODE_ENABLE_TELEMETRY", "1"),
    ];
    let r_ok = sb.run_in_dir(
        &work,
        &["run", "sandbox", "--", "-p", "hello world"],
        &env_vars,
        None,
    );
    assert_eq!(
        r_ok.status.code(),
        Some(0),
        "stderr={}",
        String::from_utf8_lossy(&r_ok.stderr)
    );
    let rec = read_json_file(&record_file);
    let argv = rec["argv"].as_array().unwrap();
    assert_eq!(argv[0], "--settings");
    assert_eq!(&argv[2..], &[json!("-p"), json!("hello world")]);
    let settings_raw = argv[1].as_str().unwrap();
    assert!(
        !settings_raw.contains(ep_key),
        "API key must NEVER appear in --settings argv!"
    );
    let settings: Value = serde_json::from_str(settings_raw).unwrap();
    assert_eq!(settings["availableModels"], json!(["custom-flash"]));
    assert_eq!(settings["apiKeyHelper"], json!(""));
    assert_eq!(
        settings["env"]["CLAUDE_CODE_DISABLE_ADVISOR_TOOL"],
        json!("1")
    );
    assert_eq!(
        settings["env"]["CLAUDE_CODE_DISABLE_1M_CONTEXT"],
        json!("1")
    );
    assert_eq!(
        settings["modelPicker"]["options"][0]["behavesAs"],
        json!("claude-sonnet-4-6")
    );
    assert_eq!(rec["env"]["ANTHROPIC_AUTH_TOKEN"], ep_key);
    assert_eq!(
        rec["env"]["ANTHROPIC_BASE_URL"],
        "https://api.example.test/anthropic"
    );
    assert_eq!(rec["env"]["ANTHROPIC_MODEL"], "custom-flash");
    assert_eq!(rec["env"]["CLAUDE_CODE_SUBAGENT_MODEL"], "custom-flash");
    assert!(rec["env"].get("OTEL_EXPORTER_OTLP_ENDPOINT").is_none());
    assert!(rec["env"].get("CLAUDE_CODE_ENABLE_TELEMETRY").is_none());

    // 2. Model override arguments refused with exit 2 without starting fake claude.
    for bad_args in [
        &["run", "sandbox", "--", "--model", "other-model"][..],
        &["run", "sandbox", "--", "--model=other-model"][..],
        &[
            "run",
            "sandbox",
            "--",
            "--fallback-model",
            "custom-flash,other",
        ][..],
        &["run", "sandbox", "--", "--advisor", "claude-opus-5-5"][..],
        &["run", "sandbox", "--", "--", "--model", "other"][..],
    ] {
        let _ = fs::remove_file(&record_file);
        let out = sb.run_in_dir(&work, bad_args, &env_vars, None);
        assert_eq!(
            out.status.code(),
            Some(2),
            "expected exit 2 for {bad_args:?}"
        );
        assert!(
            !record_file.exists(),
            "fake claude must not start for {bad_args:?}"
        );
    }

    // 3. Cross-provider resume refused with exit 2 unless `--allow-cross-provider-resume` before `--`.
    let ep_dir = profile_entry(&sb, "claude-sandbox")["configDirectory"]
        .as_str()
        .unwrap()
        .to_owned();
    let canonical_work = fs::canonicalize(&work).unwrap();
    let slug =
        claudock_core::EndpointSession::project_folder_name(canonical_work.to_str().unwrap());
    let proj_dir = Path::new(&ep_dir).join("projects").join(&slug);
    fs::create_dir_all(&proj_dir).unwrap();
    let session_id = Uuid::new_v4().to_string();
    fs::write(
        proj_dir.join(format!("{session_id}.jsonl")),
        format!(
            "{{\"parentUuid\":null,\"type\":\"user\",\"uuid\":\"u1\",\"sessionId\":\"{session_id}\",\"message\":{{\"role\":\"user\",\"content\":\"hi\"}}}}\n\
             {{\"parentUuid\":\"u1\",\"type\":\"assistant\",\"uuid\":\"a1\",\"sessionId\":\"{session_id}\",\"message\":{{\"role\":\"assistant\",\"model\":\"claude-opus-5-5\",\"content\":[]}}}}\n"
        ),
    )
    .unwrap();

    let _ = fs::remove_file(&record_file);
    let r_refused = sb.run_in_dir(
        &work,
        &["run", "sandbox", "--", "--resume", &session_id],
        &env_vars,
        None,
    );
    assert_eq!(r_refused.status.code(), Some(2));
    assert!(!record_file.exists());
    assert!(String::from_utf8_lossy(&r_refused.stderr).contains("--allow-cross-provider-resume"));

    let r_allowed = sb.run_in_dir(
        &work,
        &[
            "run",
            "sandbox",
            "--allow-cross-provider-resume",
            "--",
            "--resume",
            &session_id,
        ],
        &env_vars,
        None,
    );
    assert_eq!(r_allowed.status.code(), Some(0));
    assert!(record_file.exists());
}

#[cfg(feature = "test-endpoints")]
#[test]
fn blackbox_profile_swap_e2e() {
    let sb = CliSandbox::new();
    let work = sb.home.path().join("workspace");
    fs::create_dir_all(&work).unwrap();
    let fake_bin = install_fake_vendors(sb.home.path());
    let path_env = format!("{}:/usr/bin:/bin", fake_bin.display());
    let record_file = sb.home.path().join("swap-record.json");
    let record_str = record_file.to_string_lossy().into_owned();

    // Add shared-history profiles: alpha, beta, gamma, studio.
    for name in ["alpha", "beta", "gamma", "studio"] {
        assert_eq!(
            sb.run(&["profile", "add", name], &[]).status.code(),
            Some(0)
        );
    }
    // Add an isolated-history profile (`isolated`) with its own non-shared directory.
    let isolated_dir = make_account_dir(sb.home.path(), "isolated-dir");
    assert_eq!(
        sb.run(
            &["profile", "add", "isolated", "--directory", &isolated_dir],
            &[],
        )
        .status
        .code(),
        Some(0)
    );

    // Disable default `claude` discovery entry so swap considers only our 5 named profiles.
    let profiles_path = sb.claudock_dir().join("profiles.json");
    let mut reg: Value = serde_json::from_slice(&fs::read(&profiles_path).unwrap()).unwrap();
    for p in reg["profiles"].as_array_mut().unwrap() {
        if p["command"] == "claude" {
            p["configDirectory"] = json!("");
            p["discoveryNote"] = json!("Needs import");
        }
    }
    fs::write(&profiles_path, serde_json::to_vec_pretty(&reg).unwrap()).unwrap();

    // Write a session transcript in alpha's project folder (shared with beta/gamma/studio, NOT isolated).
    let alpha_dir = profile_entry(&sb, "claude-alpha")["configDirectory"]
        .as_str()
        .unwrap()
        .to_owned();
    let gamma_dir = profile_entry(&sb, "claude-gamma")["configDirectory"]
        .as_str()
        .unwrap()
        .to_owned();
    let canonical_work = fs::canonicalize(&work).unwrap();
    let slug =
        claudock_core::EndpointSession::project_folder_name(canonical_work.to_str().unwrap());
    let proj_dir = Path::new(&alpha_dir).join("projects").join(&slug);
    fs::create_dir_all(&proj_dir).unwrap();
    let session_id = Uuid::new_v4().to_string();
    fs::write(
        proj_dir.join(format!("{session_id}.jsonl")),
        format!(
            "{{\"parentUuid\":null,\"type\":\"user\",\"uuid\":\"u1\",\"sessionId\":\"{session_id}\",\"cwd\":\"{}\",\"message\":{{\"role\":\"user\",\"content\":\"continue me\"}}}}\n",
            canonical_work.display()
        ),
    )
    .unwrap();

    // Populate OAuth credentials in file store and start mock localhost usage server.
    let future_ms = 4_100_000_000_000i64;
    let mut cred_items = serde_json::Map::new();
    let mut token_map = std::collections::HashMap::new();
    for name in ["alpha", "beta", "gamma", "studio", "isolated"] {
        let cmd = format!("claude-{name}");
        let dir = profile_entry(&sb, &cmd)["configDirectory"]
            .as_str()
            .unwrap()
            .to_owned();
        let svc = claudock_core::profile::service_name(&cmd, &dir);
        let tok = format!("swap-token-{name}");
        token_map.insert(tok.clone(), name.to_owned());
        cred_items.insert(
            svc,
            Value::String(
                json!({
                    "claudeAiOauth": {
                        "accessToken": tok,
                        "expiresAt": future_ms,
                        "subscriptionType": "max",
                        "rateLimitTier": "default_claude_max_20x"
                    }
                })
                .to_string(),
            ),
        );
    }
    sb.write_credentials_store(&Value::Object(cred_items));

    // Minimal localhost mock usage server answering per-profile percentages.
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let port = listener.local_addr().unwrap().port();
    let endpoint = format!("http://127.0.0.1:{port}/api/oauth/usage");
    let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let stop_c = std::sync::Arc::clone(&stop);
    let server = std::thread::spawn(move || {
        use std::io::{BufRead, BufReader, Write};
        while !stop_c.load(std::sync::atomic::Ordering::Relaxed) {
            match listener.accept() {
                Ok((mut stream, _)) => {
                    stream.set_nonblocking(false).ok();
                    stream
                        .set_read_timeout(Some(std::time::Duration::from_secs(2)))
                        .ok();
                    let mut reader = BufReader::new(stream.try_clone().unwrap());
                    let mut auth = String::new();
                    loop {
                        let mut line = String::new();
                        if reader.read_line(&mut line).unwrap_or(0) == 0 || line == "\r\n" {
                            break;
                        }
                        if let Some((k, v)) = line.split_once(':')
                            && k.trim().eq_ignore_ascii_case("authorization")
                        {
                            auth = v.trim().to_owned();
                        }
                    }
                    let bearer = auth.strip_prefix("Bearer ").unwrap_or("");
                    let pct = match token_map.get(bearer).map(String::as_str) {
                        Some("isolated") => 5.0,
                        Some("studio") => 10.0,
                        Some("beta") => 25.0,
                        Some("gamma") => 25.0,
                        _ => 95.0,
                    };
                    let body = serde_json::to_vec(&json!({
                        "five_hour": {"utilization": pct, "resets_at": "2031-03-04T05:06:07Z"},
                        "seven_day": {"utilization": 10.0, "resets_at": "2031-03-09T00:00:00Z"}
                    }))
                    .unwrap();
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        body.len()
                    );
                    let _ = stream.write_all(resp.as_bytes());
                    let _ = stream.write_all(&body);
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    std::thread::sleep(std::time::Duration::from_millis(5));
                }
                Err(_) => break,
            }
        }
    });

    let env_swap = [
        ("PATH", path_env.as_str()),
        ("FAKE_RECORD", record_str.as_str()),
        ("CLAUDOCK_TEST_USAGE_ENDPOINT", endpoint.as_str()),
    ];

    // 1. `--dry-run`: excludes studio (10%), skips isolated (5%, no shared history), breaks beta/gamma 25% tie via `--prefer gamma`!
    let dry = sb.run_in_dir(
        &work,
        &[
            "profile",
            "swap",
            "--from",
            "alpha",
            "--continue",
            "--cwd",
            work.to_str().unwrap(),
            "--exclude",
            "studio",
            "--prefer",
            "gamma",
            "--max-used",
            "85",
            "--dry-run",
            "--",
            "--verbose",
        ],
        &env_swap,
        None,
    );
    assert_eq!(
        dry.status.code(),
        Some(0),
        "stderr={}",
        String::from_utf8_lossy(&dry.stderr)
    );
    assert!(!record_file.exists(), "dry-run must not launch claude");
    let dry_json: Value = serde_json::from_slice(&dry.stdout).unwrap();
    let dry_argv = dry_json["argv"].as_array().unwrap();
    assert_eq!(dry_argv[1], "run");
    assert_eq!(dry_argv[2], "gamma");
    assert_eq!(dry_argv[3], "--");
    assert_eq!(dry_argv[4], "-p");
    assert_eq!(dry_argv[5], "--resume");
    assert_eq!(dry_argv[6], session_id);
    assert_eq!(dry_argv[8], "--verbose");

    // 2. `--max-used 20` excludes beta/gamma (25%), studio is excluded, isolated lacks transcript -> exit 3!
    let no_room = sb.run_in_dir(
        &work,
        &[
            "profile",
            "swap",
            "--from",
            "alpha",
            "--continue",
            "--cwd",
            work.to_str().unwrap(),
            "--exclude",
            "studio",
            "--max-used",
            "20",
        ],
        &env_swap,
        None,
    );
    assert_eq!(no_room.status.code(), Some(3));
    assert!(
        String::from_utf8_lossy(&no_room.stderr)
            .contains("profiles with room do not share this session's current transcript")
    );

    // 3. Actual handoff executes fake claude under `gamma`'s CLAUDE_CONFIG_DIR with `--resume <id>`!
    let live = sb.run_in_dir(
        &work,
        &[
            "profile",
            "swap",
            "--from",
            "alpha",
            "--continue",
            "--cwd",
            work.to_str().unwrap(),
            "--exclude",
            "studio",
            "--prefer",
            "gamma",
            "--prompt",
            "Keep going",
            "--",
            "--verbose",
        ],
        &env_swap,
        None,
    );
    assert_eq!(
        live.status.code(),
        Some(0),
        "stderr={}",
        String::from_utf8_lossy(&live.stderr)
    );
    let rec = read_json_file(&record_file);
    assert_eq!(rec["program"], "claude");
    assert_eq!(rec["env"]["CLAUDE_CONFIG_DIR"], gamma_dir);
    assert_eq!(
        rec["argv"],
        json!(["-p", "--resume", session_id, "Keep going", "--verbose"])
    );

    stop.store(true, std::sync::atomic::Ordering::Relaxed);
    let _ = server.join();
}

#[test]
fn blackbox_profile_sync_and_pre_launch_universal_sharing() {
    let sb = CliSandbox::new();
    fs::set_permissions(sb.home.path(), fs::Permissions::from_mode(0o700)).unwrap();
    let work = sb.home.path().join("workspace");
    fs::create_dir_all(&work).unwrap();
    let fake_bin = install_fake_vendors(sb.home.path());
    let path_env = format!("{}:/usr/bin:/bin", fake_bin.display());
    let record_file = sb.home.path().join("sync-launch-record.json");
    let record_str = record_file.to_string_lossy().into_owned();

    // Create two managed Claude profiles (alpha, beta), one imported Claude profile (legacy),
    // and one Codex profile (ops).
    assert_eq!(
        sb.run(&["profile", "add", "alpha"], &[]).status.code(),
        Some(0)
    );
    assert_eq!(
        sb.run(&["profile", "add", "beta"], &[]).status.code(),
        Some(0)
    );
    let legacy_dir = make_account_dir(sb.home.path(), "legacy-claude");
    assert_eq!(
        sb.run(
            &["profile", "add", "legacy", "--directory", &legacy_dir],
            &[]
        )
        .status
        .code(),
        Some(0)
    );
    assert_eq!(
        sb.run(&["profile", "add", "ops", "--codex"], &[])
            .status
            .code(),
        Some(0)
    );

    let alpha_dir = profile_entry(&sb, "claude-alpha")["configDirectory"]
        .as_str()
        .unwrap()
        .to_owned();
    let beta_dir = profile_entry(&sb, "claude-beta")["configDirectory"]
        .as_str()
        .unwrap()
        .to_owned();

    // Seed distinct login credentials + MCP OAuth in FileStore for alpha & beta.
    let alpha_svc = claudock_core::profile::service_name("claude-alpha", &alpha_dir);
    let beta_svc = claudock_core::profile::service_name("claude-beta", &beta_dir);
    let secret_login_a = "fixture-secret-claude-login-ALPHA";
    let secret_login_b = "fixture-secret-claude-login-BETA";
    let secret_mcp_1 = "fixture-secret-mcp-token-SRV1";
    let secret_mcp_2_new = "fixture-secret-mcp-token-SRV2-NEW";
    sb.write_credentials_store(&json!({
        alpha_svc.clone(): json!({
            "claudeAiOauth": {
                "accessToken": secret_login_a,
                "refreshToken": "fixture-refresh-a",
                "expiresAt": 4_100_000_000_000i64,
                "scopes": ["user:profile"]
            },
            "mcpOAuth": {
                "srv1": {"accessToken": secret_mcp_1, "expiresAt": 2000},
                "srv2": {"accessToken": "old-srv2", "expiresAt": 1000}
            }
        }).to_string(),
        beta_svc.clone(): json!({
            "claudeAiOauth": {
                "accessToken": secret_login_b,
                "refreshToken": "fixture-refresh-b",
                "expiresAt": 4_100_000_000_000i64,
                "scopes": ["user:profile"]
            },
            "mcpOAuth": {
                "srv2": {"accessToken": secret_mcp_2_new, "expiresAt": 5000},
                "srv3": {"accessToken": "fixture-secret-mcp-token-SRV3", "expiresAt": 3000}
            }
        }).to_string(),
    }));

    // Seed local files & .claude.json with distinct oauthAccount + shared MCP servers.
    fs::create_dir_all(Path::new(&legacy_dir).join("plans")).unwrap();
    fs::write(
        Path::new(&legacy_dir).join("plans/from-legacy.md"),
        "plan\n",
    )
    .unwrap();
    fs::write(
        Path::new(&alpha_dir).join(".claude.json"),
        serde_json::to_vec_pretty(&json!({
            "oauthAccount": {"emailAddress": "alpha@fixture.test"},
            "theme": "dark",
            "mcpServers": {
                "linear": {"command": "npx", "args": ["linear-mcp"]}
            },
            "projects": {
                "/repo/x": {
                    "hasTrustDialogAccepted": true,
                    "allowedTools": ["Read"],
                    "lastCost": 2.5
                }
            }
        }))
        .unwrap(),
    )
    .unwrap();
    fs::write(
        Path::new(&beta_dir).join(".claude.json"),
        serde_json::to_vec_pretty(&json!({
            "oauthAccount": {"emailAddress": "beta@fixture.test"},
            "mcpServers": {
                "github": {"command": "npx", "args": ["github-mcp"]}
            },
            "projects": {
                "/repo/x": {
                    "allowedTools": ["Bash"],
                    "lastCost": 8.0
                }
            }
        }))
        .unwrap(),
    )
    .unwrap();

    // 1. `profile sync --dry-run --json` reports exact planned changes, prints ZERO secrets, and mutates nothing.
    let dry = sb.run(&["profile", "sync", "--dry-run", "--json"], &[]);
    assert_eq!(
        dry.status.code(),
        Some(0),
        "stderr={}",
        String::from_utf8_lossy(&dry.stderr)
    );
    let dry_stdout = String::from_utf8(dry.stdout).unwrap();
    let dry_stderr = String::from_utf8(dry.stderr).unwrap();
    for secret in [
        secret_login_a,
        secret_login_b,
        secret_mcp_1,
        secret_mcp_2_new,
    ] {
        assert!(!dry_stdout.contains(secret) && !dry_stderr.contains(secret));
    }
    let dry_json: Value = serde_json::from_str(&dry_stdout).unwrap();
    assert_eq!(dry_json["dryRun"], true);
    assert_eq!(dry_json["profilesScanned"], 4); // default + alpha + beta + legacy (NOT ops codex)
    assert!(dry_json["linksCreated"].as_u64().unwrap() > 0);
    assert!(dry_json["claudeJsonUpdated"].as_u64().unwrap() >= 3);
    assert_eq!(dry_json["mcpOAuthUpdated"], 2);
    assert!(
        !Path::new(&legacy_dir).join("plans").is_symlink(),
        "dry-run must not modify filesystem"
    );

    // 2. `profile sync --no-mcp-oauth` syncs workspace + .claude.json while leaving mcpOAuth untouched!
    let no_oauth = sb.run(&["profile", "sync", "--no-mcp-oauth", "--json"], &[]);
    assert_eq!(no_oauth.status.code(), Some(0));
    let no_oauth_json: Value = serde_json::from_slice(&no_oauth.stdout).unwrap();
    assert_eq!(no_oauth_json["mcpOAuthUpdated"], 0);
    assert!(Path::new(&legacy_dir).join("plans").is_symlink());
    assert!(
        sb.home
            .path()
            .join(".claude/plans/from-legacy.md")
            .is_file()
    );
    // Verify mcpOAuth was NOT touched yet.
    let store_before: Value =
        serde_json::from_slice(&fs::read(&sb.cred_store_path).unwrap()).unwrap();
    let alpha_doc_before: Value =
        serde_json::from_str(store_before["items"][&alpha_svc].as_str().unwrap()).unwrap();
    assert!(alpha_doc_before["mcpOAuth"].get("srv3").is_none());

    // 3. Full `profile sync` merges mcpOAuth while keeping claudeAiOauth isolated and printing zero secrets!
    let full = sb.run(&["profile", "sync"], &[]);
    assert_eq!(full.status.code(), Some(0));
    let full_out = String::from_utf8(full.stdout).unwrap();
    let full_err = String::from_utf8(full.stderr).unwrap();
    for secret in [
        secret_login_a,
        secret_login_b,
        secret_mcp_1,
        secret_mcp_2_new,
    ] {
        assert!(!full_out.contains(secret) && !full_err.contains(secret));
    }
    assert!(full_out.contains("Synced 4 Claude profile(s):"));
    assert!(full_out.contains("2 MCP OAuth store(s) updated"));

    let store_after: Value =
        serde_json::from_slice(&fs::read(&sb.cred_store_path).unwrap()).unwrap();
    let alpha_doc: Value =
        serde_json::from_str(store_after["items"][&alpha_svc].as_str().unwrap()).unwrap();
    let beta_doc: Value =
        serde_json::from_str(store_after["items"][&beta_svc].as_str().unwrap()).unwrap();
    assert_eq!(alpha_doc["claudeAiOauth"]["accessToken"], secret_login_a);
    assert_eq!(beta_doc["claudeAiOauth"]["accessToken"], secret_login_b);
    assert_eq!(alpha_doc["mcpOAuth"]["srv2"]["expiresAt"], 5000);
    assert_eq!(alpha_doc["mcpOAuth"]["srv3"]["expiresAt"], 3000);
    assert_eq!(beta_doc["mcpOAuth"]["srv1"]["expiresAt"], 2000);
    assert_eq!(beta_doc["mcpOAuth"]["srv2"]["expiresAt"], 5000);

    // 4. Automatic pre-launch sync on `claudock run`:
    //    Add a new custom memory file + a brand-new MCP server in profile A (`alpha`), then launch
    //    profile B (`beta`) via `claudock run beta` and verify beta immediately sees BOTH while
    //    keeping its own login token and oauthAccount!
    fs::write(
        Path::new(&alpha_dir).join("memory/from-alpha.md"),
        "shared memory note\n",
    )
    .unwrap();
    let mut alpha_cj: Value =
        serde_json::from_slice(&fs::read(Path::new(&alpha_dir).join(".claude.json")).unwrap())
            .unwrap();
    alpha_cj["mcpServers"]["postgres"] = json!({"command": "pg-mcp"});
    alpha_cj["editorMode"] = json!("vim");
    fs::write(
        Path::new(&alpha_dir).join(".claude.json"),
        serde_json::to_vec_pretty(&alpha_cj).unwrap(),
    )
    .unwrap();
    // Also add a brand-new custom top-level file in ~/.claude to verify pre-launch symlinking.
    fs::write(sb.home.path().join(".claude/new-shared.yaml"), "ok: true\n").unwrap();

    let run_beta = sb.run_in_dir(
        &work,
        &["run", "beta", "--", "-p", "verify"],
        &[
            ("PATH", path_env.as_str()),
            ("FAKE_RECORD", record_str.as_str()),
        ],
        None,
    );
    assert_eq!(
        run_beta.status.code(),
        Some(0),
        "stderr={}",
        String::from_utf8_lossy(&run_beta.stderr)
    );
    let rec = read_json_file(&record_file);
    assert_eq!(rec["env"]["CLAUDE_CONFIG_DIR"], beta_dir);

    // Beta now sees the new shared file, memory file, MCP server, and setting — with its own login intact!
    assert_eq!(
        fs::read_to_string(Path::new(&beta_dir).join("memory/from-alpha.md")).unwrap(),
        "shared memory note\n"
    );
    assert_eq!(
        fs::read_to_string(Path::new(&beta_dir).join("new-shared.yaml")).unwrap(),
        "ok: true\n"
    );
    let beta_cj: Value =
        serde_json::from_slice(&fs::read(Path::new(&beta_dir).join(".claude.json")).unwrap())
            .unwrap();
    assert_eq!(beta_cj["oauthAccount"]["emailAddress"], "beta@fixture.test");
    assert_eq!(beta_cj["mcpServers"]["postgres"]["command"], "pg-mcp");
    assert_eq!(beta_cj["mcpServers"]["linear"]["command"], "npx");
    assert_eq!(beta_cj["mcpServers"]["github"]["command"], "npx");
    assert_eq!(beta_cj["editorMode"], "vim");
    assert_eq!(beta_cj["projects"]["/repo/x"]["lastCost"], 8.0);
    assert_eq!(
        beta_cj["projects"]["/repo/x"]["hasTrustDialogAccepted"],
        true
    );

    // Invalid sync flag exits 2.
    let bad = sb.run(&["profile", "sync", "--unknown"], &[]);
    assert_eq!(bad.status.code(), Some(2));
}
