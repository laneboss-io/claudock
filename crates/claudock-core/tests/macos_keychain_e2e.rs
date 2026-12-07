#![cfg(target_os = "macos")]

use chrono::DateTime;
use claudock_core::credentials::{KEYCHAIN_WRITE_LIMIT, KeychainWriteTier};
use claudock_core::profile::shared_state::sync_mcp_oauth_with;
use claudock_core::{
    CredentialRefresher, CredentialStore, MonitorError, OAuthRefreshResult, Profile,
    RefreshDependencies, SharedWorkspaceSyncReport, StoredCredentials,
};
use serde_json::{Value, json};
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Instant;
use tempfile::TempDir;
use uuid::Uuid;

struct TempKeychain {
    _root: TempDir,
    keychain_path: PathBuf,
    profile: Profile,
    service: String,
    account: String,
    password: String,
}

impl Drop for TempKeychain {
    fn drop(&mut self) {
        let _ = Command::new("/usr/bin/security")
            .args(["delete-keychain"])
            .arg(&self.keychain_path)
            .output();
    }
}

impl TempKeychain {
    fn create(seed: Vec<u8>) -> Self {
        let root = tempfile::tempdir().expect("tempdir");
        let config_dir = root.path().join("account");
        fs::create_dir_all(&config_dir).expect("create config dir");
        fs::set_permissions(&config_dir, fs::Permissions::from_mode(0o700)).expect("chmod 700");

        let profile = Profile::new("claude-fixture", config_dir.to_string_lossy().into_owned());
        let service = CredentialStore::service_name(&profile);
        let account = std::env::var("USER").expect("USER env");
        let password = Uuid::new_v4().to_string();
        let keychain_path = root.path().join("isolated.keychain-db");

        let kc = Self {
            _root: root,
            keychain_path,
            profile,
            service,
            account,
            password,
        };

        kc.require_security(&[
            "create-keychain",
            "-p",
            &kc.password,
            kc.keychain_path.to_str().unwrap(),
        ]);
        kc.require_security(&[
            "unlock-keychain",
            "-p",
            &kc.password,
            kc.keychain_path.to_str().unwrap(),
        ]);
        let seed_hex = hex_encode(&seed);
        kc.require_security(&[
            "add-generic-password",
            "-a",
            &kc.account,
            "-s",
            &kc.service,
            "-X",
            &seed_hex,
            kc.keychain_path.to_str().unwrap(),
        ]);
        kc
    }

    fn run_security(&self, args: &[&str]) -> (Vec<u8>, i32) {
        let out = Command::new("/usr/bin/security")
            .args(args)
            .output()
            .expect("spawn /usr/bin/security");
        (out.stdout, out.status.code().unwrap_or(-1))
    }

    fn require_security(&self, args: &[&str]) -> Vec<u8> {
        let (out, status) = self.run_security(args);
        assert_eq!(status, 0, "security {args:?} failed with status {status}");
        out
    }

    fn read(&self) -> StoredCredentials {
        CredentialStore::read_stored_keychain(
            &self.profile,
            &self.account,
            Some(&self.keychain_path),
        )
        .expect("read isolated keychain")
    }

    fn write(&self, data: &[u8], replacing: &StoredCredentials) -> Result<(), MonitorError> {
        CredentialStore::write_stored(data, replacing)
    }

    fn persistent_ref(&self) -> Result<Vec<u8>, MonitorError> {
        CredentialStore::existing_keychain_identity(
            &self.service,
            &self.account,
            Some(&self.keychain_path),
        )
    }

    fn printed_value(&self) -> (Vec<u8>, i32) {
        self.run_security(&[
            "find-generic-password",
            "-a",
            &self.account,
            "-s",
            &self.service,
            "-w",
            self.keychain_path.to_str().unwrap(),
        ])
    }

    fn access_list(&self) -> String {
        let dump = String::from_utf8(self.require_security(&[
            "dump-keychain",
            "-a",
            self.keychain_path.to_str().unwrap(),
        ]))
        .expect("utf8 dump");
        let idx = dump.find("\naccess:").expect("access section in dump");
        dump[idx..].to_owned()
    }
}

fn hex_encode(bytes: &[u8]) -> String {
    let mut s = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        use std::fmt::Write as _;
        let _ = write!(&mut s, "{b:02x}");
    }
    s
}

fn credential_doc(size: usize, access: &str, refresh: &str, note: Option<&str>) -> Vec<u8> {
    let build = |padding: usize| -> Vec<u8> {
        let mut server = serde_json::Map::new();
        server.insert("token".to_owned(), Value::String("x".repeat(padding)));
        if let Some(note) = note {
            server.insert("note".to_owned(), Value::String(note.to_owned()));
        }
        serde_json::to_vec(&json!({
            "claudeAiOauth": {
                "accessToken": access,
                "refreshToken": refresh,
                "expiresAt": 1_789_000_000_000i64,
                "scopes": ["user:profile"],
            },
            "mcpOAuth": {
                "fixture-server": Value::Object(server),
            },
        }))
        .unwrap()
    };
    let base = build(0).len();
    assert!(size >= base, "size {size} smaller than base {base}");
    let out = build(size - base);
    assert_eq!(out.len(), size);
    out
}

#[test]
fn keychain_three_tier_writes_preserve_ref_acl_and_exact_ascii() {
    let seed = credential_doc(1_000, "fixture-old-access", "fixture-old-refresh", None);
    let kc = TempKeychain::create(seed);

    let mut record = kc.read();
    assert_eq!(record.data.len(), 1_000);
    let initial_ref = kc.persistent_ref().unwrap();
    let initial_acl = kc.access_list();
    assert!(initial_acl.contains("/usr/bin/security"), "{initial_acl}");

    // Tier 1 (~1 KB stdin -X), Tier 2 (2,107 B stdin -w), Tier 3 (50 KB argv -X).
    let cases = [
        (1_000usize, KeychainWriteTier::StdinHex),
        (2_107usize, KeychainWriteTier::StdinAscii),
        (50_000usize, KeychainWriteTier::ArgvHex),
    ];

    for (idx, (size, expected_tier)) in cases.into_iter().enumerate() {
        let updated = credential_doc(
            size,
            &format!("fixture-access-{idx}"),
            &format!("fixture-refresh-{idx}"),
            None,
        );
        let tier = CredentialStore::select_keychain_write_tier(
            &updated,
            &kc.account,
            &kc.service,
            Some(&kc.keychain_path),
        )
        .unwrap();
        assert_eq!(tier, expected_tier, "size {size} selected wrong tier");

        kc.write(&updated, &record).unwrap();
        assert_eq!(kc.persistent_ref().unwrap(), initial_ref);
        assert_eq!(kc.access_list(), initial_acl);

        let (printed, status) = kc.printed_value();
        assert_eq!(status, 0);
        let mut expected_printed = updated.clone();
        expected_printed.push(b'\n');
        assert_eq!(printed, expected_printed);

        record = kc.read();
        assert_eq!(record.data, updated);
    }
}

#[test]
fn tier2_roundtrips_every_printable_ascii_character() {
    let seed = credential_doc(2_107, "fixture-old-access", "fixture-old-refresh", None);
    let kc = TempKeychain::create(seed);
    let record = kc.read();

    let all_ascii: String = (0x20u8..=0x7Eu8).map(char::from).collect();
    let payload = credential_doc(
        2_300,
        "fixture-ascii-access",
        "fixture-ascii-refresh",
        Some(&all_ascii),
    );
    assert!(payload.iter().all(|&b| (0x20..=0x7E).contains(&b)));
    let tier = CredentialStore::select_keychain_write_tier(
        &payload,
        &kc.account,
        &kc.service,
        Some(&kc.keychain_path),
    )
    .unwrap();
    assert_eq!(tier, KeychainWriteTier::StdinAscii);

    kc.write(&payload, &record).unwrap();
    let (printed, status) = kc.printed_value();
    assert_eq!(status, 0);
    let mut expected = payload.clone();
    expected.push(b'\n');
    assert_eq!(printed, expected);

    let parsed: Value = serde_json::from_slice(&kc.read().data).unwrap();
    assert_eq!(parsed["mcpOAuth"]["fixture-server"]["note"], all_ascii);
}

#[test]
fn refresher_e2e_preserves_mcp_oauth_and_escapes_unicode_to_plain_ascii() {
    let note = "採樣🌿";
    let seed = credential_doc(
        6_000,
        "fixture-old-access",
        "fixture-old-refresh",
        Some(note),
    );
    let seed_root: Value = serde_json::from_slice(&seed).unwrap();
    let kc = TempKeychain::create(seed);

    // Non-ASCII bytes cause `security -w` to output hex (not starting with `{`).
    let (before_printed, before_status) = kc.printed_value();
    assert_eq!(before_status, 0);
    assert_ne!(before_printed.first().copied(), Some(b'{'));

    let initial_ref = kc.persistent_ref().unwrap();
    let initial_acl = kc.access_list();
    let previous = kc.read().credentials().unwrap();

    let renewal = OAuthRefreshResult::parse(
        br#"{"access_token":"fixture-new-access","refresh_token":"fixture-new-refresh","expires_in":3600,"scope":"user:profile"}"#,
        &previous,
        DateTime::from_timestamp(1_800_000_000, 0).unwrap(),
    )
    .unwrap();

    let writes = Arc::new(AtomicUsize::new(0));
    let exchanges = Arc::new(AtomicUsize::new(0));
    let writes_c = Arc::clone(&writes);
    let exchanges_c = Arc::clone(&exchanges);
    let account = kc.account.clone();
    let kc_path = kc.keychain_path.clone();

    let refresher = CredentialRefresher::with_dependencies(RefreshDependencies {
        read: Arc::new(move |p| CredentialStore::read_stored_keychain(p, &account, Some(&kc_path))),
        write: Arc::new(move |data, replacing| {
            writes_c.fetch_add(1, Ordering::SeqCst);
            CredentialStore::write_stored(data, replacing)
        }),
        exchange: Arc::new(move |_| {
            exchanges_c.fetch_add(1, Ordering::SeqCst);
            Ok(renewal.clone())
        }),
        now: Arc::new(|| DateTime::from_timestamp(1_800_000_000, 0).unwrap()),
    });

    let refreshed = refresher.refresh(&kc.profile, &previous).unwrap();
    assert_eq!(refreshed.access_token, "fixture-new-access");
    assert_eq!(
        refreshed.refresh_token.as_deref(),
        Some("fixture-new-refresh")
    );
    assert_eq!(exchanges.load(Ordering::SeqCst), 1);
    assert_eq!(writes.load(Ordering::SeqCst), 2);

    let (printed, status) = kc.printed_value();
    assert_eq!(status, 0);
    assert_eq!(printed.last().copied(), Some(b'\n'));
    let json_bytes = &printed[..printed.len() - 1];
    assert!(json_bytes.len() > 2_107);
    assert!(
        json_bytes.iter().all(|&b| (0x20..=0x7E).contains(&b)),
        "security -w must print pure printable ASCII JSON, never hex"
    );
    let json_text = std::str::from_utf8(json_bytes).unwrap();
    assert!(json_text.contains(r"\u63a1\u6a23\ud83c\udf3f"));

    let root: Value = serde_json::from_slice(json_bytes).unwrap();
    assert_eq!(root["claudeAiOauth"]["accessToken"], "fixture-new-access");
    assert_eq!(root["claudeAiOauth"]["refreshToken"], "fixture-new-refresh");
    assert_eq!(root["mcpOAuth"], seed_root["mcpOAuth"]);
    assert_eq!(root["mcpOAuth"]["fixture-server"]["note"], note);
    assert_eq!(kc.persistent_ref().unwrap(), initial_ref);
    assert_eq!(kc.access_list(), initial_acl);
}

#[test]
fn deleted_item_reports_credential_changed_and_never_recreates() {
    let seed = credential_doc(2_107, "fixture-old-access", "fixture-old-refresh", None);
    let kc = TempKeychain::create(seed);
    let record = kc.read();
    let updated = credential_doc(2_107, "fixture-new-access", "fixture-new-refresh", None);

    kc.require_security(&[
        "delete-generic-password",
        "-a",
        &kc.account,
        "-s",
        &kc.service,
        kc.keychain_path.to_str().unwrap(),
    ]);

    assert_eq!(
        kc.write(&updated, &record),
        Err(MonitorError::CredentialChanged)
    );
    assert_eq!(kc.printed_value().1, 44);
    assert_eq!(kc.persistent_ref(), Err(MonitorError::CredentialChanged));
}

#[test]
fn externally_modified_item_reports_credential_changed_and_preserves_external() {
    let seed = credential_doc(2_107, "fixture-old-access", "fixture-old-refresh", None);
    let kc = TempKeychain::create(seed);
    let record = kc.read();

    let external = credential_doc(
        2_300,
        "fixture-external-access",
        "fixture-external-refresh",
        None,
    );
    let ext_hex = hex_encode(&external);
    kc.require_security(&[
        "add-generic-password",
        "-U",
        "-a",
        &kc.account,
        "-s",
        &kc.service,
        "-X",
        &ext_hex,
        kc.keychain_path.to_str().unwrap(),
    ]);

    let updated = credential_doc(2_107, "fixture-new-access", "fixture-new-refresh", None);
    assert_eq!(
        kc.write(&updated, &record),
        Err(MonitorError::CredentialChanged)
    );

    let mut expected = external;
    expected.push(b'\n');
    assert_eq!(kc.printed_value().0, expected);
}

#[test]
fn locked_temp_keychain_fast_fails_without_prompt_and_preserves_item() {
    let seed = credential_doc(2_107, "fixture-old-access", "fixture-old-refresh", None);
    let kc = TempKeychain::create(seed);
    let record = kc.read();
    let updated = credential_doc(2_107, "fixture-new-access", "fixture-new-refresh", None);

    kc.require_security(&["lock-keychain", kc.keychain_path.to_str().unwrap()]);
    let started = Instant::now();
    assert_eq!(
        kc.write(&updated, &record),
        Err(MonitorError::CredentialWriteFailed)
    );
    assert!(
        started.elapsed().as_secs_f64() < 1.0,
        "locked keychain must fast-fail before security prompts"
    );

    kc.require_security(&[
        "unlock-keychain",
        "-p",
        &kc.password,
        kc.keychain_path.to_str().unwrap(),
    ]);
    let mut expected = record.data.clone();
    expected.push(b'\n');
    assert_eq!(kc.printed_value().0, expected);
}

#[test]
fn oversized_invalid_and_bad_selectors_are_rejected_without_touching_item() {
    let seed = credential_doc(2_107, "fixture-old-access", "fixture-old-refresh", None);
    let kc = TempKeychain::create(seed);
    let record = kc.read();
    let initial_ref = kc.persistent_ref().unwrap();

    let oversized_kc = credential_doc(
        KEYCHAIN_WRITE_LIMIT + 1,
        "fixture-old-access",
        "fixture-old-refresh",
        None,
    );
    let oversized_max =
        credential_doc(1_048_577, "fixture-old-access", "fixture-old-refresh", None);
    for invalid in [
        oversized_kc,
        oversized_max,
        b"not-json".to_vec(),
        b"{}".to_vec(),
        br#"{"claudeAiOauth":{}}"#.to_vec(),
    ] {
        assert_eq!(
            kc.write(&invalid, &record),
            Err(MonitorError::CredentialWriteFailed)
        );
    }

    let updated = credential_doc(2_107, "fixture-new-access", "fixture-new-refresh", None);
    for bad_account in ["", "user\" -s other", "user\n", "user\r", "$(id)", "a\\b"] {
        assert_eq!(
            CredentialStore::update_existing_keychain(
                &updated,
                &record,
                &kc.service,
                bad_account,
                Some(&kc.keychain_path),
            ),
            Err(MonitorError::CredentialWriteFailed)
        );
    }
    for bad_service in [
        "other-service",
        "Claude Code-credentials-123456789",
        "Claude Code-credentials\n",
    ] {
        assert_eq!(
            CredentialStore::update_existing_keychain(
                &updated,
                &record,
                bad_service,
                &kc.account,
                Some(&kc.keychain_path),
            ),
            Err(MonitorError::CredentialWriteFailed)
        );
    }
    assert_eq!(
        CredentialStore::update_existing_keychain(
            &updated,
            &record,
            &kc.service,
            &kc.account,
            Some(std::path::Path::new("relative.keychain-db")),
        ),
        Err(MonitorError::CredentialWriteFailed)
    );

    assert_eq!(kc.persistent_ref().unwrap(), initial_ref);
    let mut expected = record.data.clone();
    expected.push(b'\n');
    assert_eq!(kc.printed_value().0, expected);
}

#[test]
fn mcp_oauth_sync_on_isolated_keychain_preserves_ref_acl_ascii_and_claude_login() {
    let root = tempfile::tempdir().expect("tempdir");
    let dir_a = root.path().join("acct-alpha");
    let dir_b = root.path().join("acct-beta");
    for d in [&dir_a, &dir_b] {
        fs::create_dir_all(d).expect("create config dir");
        fs::set_permissions(d, fs::Permissions::from_mode(0o700)).expect("chmod 700");
    }
    let prof_a = Profile::new("claude-alpha", dir_a.to_string_lossy().into_owned());
    let prof_b = Profile::new("claude-beta", dir_b.to_string_lossy().into_owned());
    let svc_a = CredentialStore::service_name(&prof_a);
    let svc_b = CredentialStore::service_name(&prof_b);
    let account = std::env::var("USER").expect("USER env");
    let password = Uuid::new_v4().to_string();
    let kc_path = root.path().join("mcp-sync.keychain-db");
    let kc_str = kc_path.to_str().unwrap().to_owned();

    struct CleanupKeychain(PathBuf);
    impl Drop for CleanupKeychain {
        fn drop(&mut self) {
            let _ = Command::new("/usr/bin/security")
                .args(["delete-keychain"])
                .arg(&self.0)
                .output();
        }
    }
    let _cleanup = CleanupKeychain(kc_path.clone());

    let run_sec = |args: &[&str]| -> (Vec<u8>, i32) {
        let out = Command::new("/usr/bin/security")
            .args(args)
            .output()
            .expect("spawn /usr/bin/security");
        (out.stdout, out.status.code().unwrap_or(-1))
    };

    assert_eq!(run_sec(&["create-keychain", "-p", &password, &kc_str]).1, 0);
    assert_eq!(run_sec(&["unlock-keychain", "-p", &password, &kc_str]).1, 0);

    let seed_a = serde_json::to_vec(&json!({
        "claudeAiOauth": {
            "accessToken": "fixture-login-token-A",
            "refreshToken": "fixture-login-refresh-A",
            "expiresAt": 1_800_000_000_000i64,
            "scopes": ["user:profile"]
        },
        "mcpOAuth": {
            "srv1": {"accessToken": "mcp-srv1-tok", "expiresAt": 2000, "note": "採樣🌿"},
            "srv2": {"accessToken": "mcp-srv2-old", "expiresAt": 1000}
        },
        "mcpOAuthClientConfig": {
            "srv1": {"clientId": "cid-1"},
            "srv2": {"clientId": "cid-2-old"}
        }
    }))
    .unwrap();
    let seed_b = serde_json::to_vec(&json!({
        "claudeAiOauth": {
            "accessToken": "fixture-login-token-B",
            "refreshToken": "fixture-login-refresh-B",
            "expiresAt": 1_800_000_000_000i64,
            "scopes": ["user:profile"]
        },
        "mcpOAuth": {
            "srv2": {"accessToken": "mcp-srv2-new", "expiresAt": 5000},
            "srv3": {"accessToken": "mcp-srv3-tok", "expiresAt": 3000}
        },
        "mcpOAuthClientConfig": {
            "srv2": {"clientId": "cid-2-new"},
            "srv3": {"clientId": "cid-3"}
        }
    }))
    .unwrap();

    for (svc, seed) in [(&svc_a, &seed_a), (&svc_b, &seed_b)] {
        let hex = hex_encode(seed);
        assert_eq!(
            run_sec(&[
                "add-generic-password",
                "-a",
                &account,
                "-s",
                svc,
                "-X",
                &hex,
                &kc_str,
            ])
            .1,
            0
        );
    }

    let ref_a_before =
        CredentialStore::existing_keychain_identity(&svc_a, &account, Some(&kc_path)).unwrap();
    let ref_b_before =
        CredentialStore::existing_keychain_identity(&svc_b, &account, Some(&kc_path)).unwrap();
    let strip_mdat = |dump: String| -> String {
        dump.lines()
            .filter(|line| !line.contains("\"mdat\""))
            .collect::<Vec<_>>()
            .join("\n")
    };
    let acl_before =
        strip_mdat(String::from_utf8(run_sec(&["dump-keychain", "-a", &kc_str]).0).unwrap());

    let profiles = vec![prof_a.clone(), prof_b.clone()];
    let mut report = SharedWorkspaceSyncReport::default();
    sync_mcp_oauth_with(
        &profiles,
        None,
        false,
        |p| CredentialStore::read_stored_keychain(p, &account, Some(&kc_path)),
        CredentialStore::write_stored,
        &mut report,
    );

    assert_eq!(report.mcp_oauth_updated, 2);
    assert_eq!(report.mcp_oauth_servers, vec!["srv1", "srv2", "srv3"]);
    assert!(report.warnings.is_empty(), "warnings={:?}", report.warnings);

    // Persistent refs & ACLs MUST remain identical (XARA-safe `/usr/bin/security` write).
    assert_eq!(
        CredentialStore::existing_keychain_identity(&svc_a, &account, Some(&kc_path)).unwrap(),
        ref_a_before
    );
    assert_eq!(
        CredentialStore::existing_keychain_identity(&svc_b, &account, Some(&kc_path)).unwrap(),
        ref_b_before
    );
    let acl_after =
        strip_mdat(String::from_utf8(run_sec(&["dump-keychain", "-a", &kc_str]).0).unwrap());
    assert_eq!(acl_after, acl_before);

    // Verify `/usr/bin/security -w` prints pure ASCII JSON (never hex) with unicode escaped,
    // claudeAiOauth untouched per profile, and merged mcpOAuth + mcpOAuthClientConfig identical!
    for (svc, expected_login, expected_refresh) in [
        (&svc_a, "fixture-login-token-A", "fixture-login-refresh-A"),
        (&svc_b, "fixture-login-token-B", "fixture-login-refresh-B"),
    ] {
        let (printed, status) = run_sec(&[
            "find-generic-password",
            "-a",
            &account,
            "-s",
            svc,
            "-w",
            &kc_str,
        ]);
        assert_eq!(status, 0);
        assert_eq!(printed.last().copied(), Some(b'\n'));
        let json_bytes = &printed[..printed.len() - 1];
        assert!(
            json_bytes.iter().all(|&b| (0x20..=0x7E).contains(&b)),
            "security -w must print pure printable ASCII JSON, never hex"
        );
        let text = std::str::from_utf8(json_bytes).unwrap();
        assert!(text.contains(r"\u63a1\u6a23\ud83c\udf3f"));

        let parsed: Value = serde_json::from_slice(json_bytes).unwrap();
        assert_eq!(parsed["claudeAiOauth"]["accessToken"], expected_login);
        assert_eq!(parsed["claudeAiOauth"]["refreshToken"], expected_refresh);
        assert_eq!(parsed["mcpOAuth"]["srv1"]["expiresAt"], 2000);
        assert_eq!(parsed["mcpOAuth"]["srv1"]["note"], "採樣🌿");
        assert_eq!(parsed["mcpOAuth"]["srv2"]["accessToken"], "mcp-srv2-new");
        assert_eq!(parsed["mcpOAuth"]["srv2"]["expiresAt"], 5000);
        assert_eq!(parsed["mcpOAuth"]["srv3"]["expiresAt"], 3000);
        assert_eq!(parsed["mcpOAuthClientConfig"]["srv1"]["clientId"], "cid-1");
        assert_eq!(
            parsed["mcpOAuthClientConfig"]["srv2"]["clientId"],
            "cid-2-new"
        );
        assert_eq!(parsed["mcpOAuthClientConfig"]["srv3"]["clientId"], "cid-3");
    }

    // Second sync is idempotent (0 writes).
    let mut second = SharedWorkspaceSyncReport::default();
    sync_mcp_oauth_with(
        &profiles,
        None,
        false,
        |p| CredentialStore::read_stored_keychain(p, &account, Some(&kc_path)),
        CredentialStore::write_stored,
        &mut second,
    );
    assert_eq!(second.mcp_oauth_updated, 0);
}
