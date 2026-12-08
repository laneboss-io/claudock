import ClaudockCore
import CryptoKit
import Foundation
import XCTest

final class ClaudockCoreTests: XCTestCase {
    private func withTempHome(_ body: (URL) throws -> Void) throws {
        let root = FileManager.default.temporaryDirectory
            .appendingPathComponent("claudock-ffi-swift-\(UUID().uuidString)", isDirectory: true)
        try FileManager.default.createDirectory(at: root, withIntermediateDirectories: true)
        try FileManager.default.setAttributes([.posixPermissions: 0o700], ofItemAtPath: root.path)
        defer { try? FileManager.default.removeItem(at: root) }
        try body(root)
    }

    private func withFileCredentialStore(in home: URL, _ body: () throws -> Void) throws {
        let claudock = home.appendingPathComponent("Library/Application Support/Claudock", isDirectory: true)
        try FileManager.default.createDirectory(at: claudock, withIntermediateDirectories: true)
        try FileManager.default.setAttributes([.posixPermissions: 0o700], ofItemAtPath: claudock.path)
        let storePath = claudock.appendingPathComponent("credentials.json").path
        let previous = ProcessInfo.processInfo.environment["CLAUDOCK_CREDENTIAL_STORE"]
        setenv("CLAUDOCK_CREDENTIAL_STORE", "file:\(storePath)", 1)
        defer {
            if let previous {
                setenv("CLAUDOCK_CREDENTIAL_STORE", previous, 1)
            } else {
                unsetenv("CLAUDOCK_CREDENTIAL_STORE")
            }
        }
        try body()
    }

    func testABIVersionAndServiceNameParity() throws {
        XCTAssertEqual(ClaudockKernel.abiVersion(), 1)
        XCTAssertEqual(
            try ClaudockKernel.serviceName(command: "claude", configDirectory: "/Users/test/.claude"),
            "Claude Code-credentials"
        )

        let nfd = "/Users/test/cafe\u{0301}"
        let nfc = "/Users/test/caf\u{00e9}"
        let expectedHash = SHA256.hash(data: Data(nfc.utf8))
            .map { String(format: "%02x", $0) }
            .joined()
            .prefix(8)
        let expected = "Claude Code-credentials-\(expectedHash)"
        XCTAssertEqual(try ClaudockKernel.serviceName(command: "claude-cafe", configDirectory: nfd), expected)
        XCTAssertEqual(try ClaudockKernel.serviceName(command: "claude-cafe", configDirectory: nfc), expected)
    }

    func testListProfilesReadsV4RegistryAndCodexCompanion() throws {
        try withTempHome { home in
            let claudock = home.appendingPathComponent("Library/Application Support/Claudock", isDirectory: true)
            try FileManager.default.createDirectory(at: claudock, withIntermediateDirectories: true)

            let mainRegistry: [String: Any] = [
                "version": 4,
                "subscriptionOnlyMigration": 1,
                "suppressedCommands": [],
                "suppressedDirectories": [],
                "profiles": [
                    [
                        "command": "claude",
                        "configDirectory": home.appendingPathComponent(".claude").path,
                        "isVertex": false,
                        "managed": false,
                        "registryID": UUID().uuidString,
                    ],
                    [
                        "command": "claude-work",
                        "configDirectory": home.appendingPathComponent("work").path,
                        "isVertex": false,
                        "managed": true,
                        "registryID": UUID().uuidString,
                    ],
                    [
                        "command": "claude-deepseek",
                        "configDirectory": home.appendingPathComponent("ds").path,
                        "isVertex": false,
                        "managed": true,
                        "registryID": UUID().uuidString,
                        "authKind": "endpoint",
                        "endpoint": [
                            "baseURL": "https://api.deepseek.com/anthropic",
                            "model": "deepseek-flash",
                            "behavesAs": "claude-sonnet-4-6",
                        ],
                    ],
                ],
            ]
            let mainData = try JSONSerialization.data(withJSONObject: mainRegistry, options: [.sortedKeys])
            try mainData.write(to: claudock.appendingPathComponent("profiles.json"))

            let codexRegistry: [String: Any] = [
                "version": 1,
                "suppressedCommands": [],
                "suppressedDirectories": [],
                "profiles": [
                    [
                        "command": "codex-ops",
                        "configDirectory": home.appendingPathComponent("codex-ops").path,
                        "isVertex": false,
                        "managed": true,
                        "registryID": UUID().uuidString,
                        "authKind": "codex",
                    ],
                ],
            ]
            let codexData = try JSONSerialization.data(withJSONObject: codexRegistry, options: [.sortedKeys])
            try codexData.write(to: claudock.appendingPathComponent("codex-profiles.json"))

            let profiles = try ClaudockKernel.listProfiles(home: home.path)
            XCTAssertEqual(profiles.map(\.command), ["claude", "claude-deepseek", "claude-work", "codex-ops"])
            XCTAssertEqual(profiles[1].endpoint?.baseURL, "https://api.deepseek.com/anthropic")
            XCTAssertEqual(profiles[1].endpoint?.behavesAs, "claude-sonnet-4-6")
            XCTAssertEqual(profiles[3].authKind, "codex")
        }
    }

    func testReadUsageCacheParsesSwiftFormatAndFiltersStaleFuture() throws {
        try withTempHome { home in
            let claudock = home.appendingPathComponent("Library/Application Support/Claudock", isDirectory: true)
            try FileManager.default.createDirectory(at: claudock, withIntermediateDirectories: true)

            let now = Date(timeIntervalSince1970: 1_800_000_000)
            let cacheJSON = """
            {
              "version": 1,
              "profiles": {
                "Claude Code-credentials-0a1b2c3d": {
                  "reading": {
                    "plan": "max20x",
                    "fetchedAt": "2027-01-15T07:59:00.000Z",
                    "windows": [
                      {
                        "id": "five_hour",
                        "title": "5-hour session",
                        "percent": 42.5,
                        "resetsAt": "2027-01-15T09:00:00.000Z"
                      }
                    ],
                    "extraUsageEnabled": false
                  },
                  "retryAt": "2027-01-15T08:05:00.000Z",
                  "rateLimits": 2
                },
                "Claude Code-credentials-11111111": {
                  "reading": {
                    "plan": "pro",
                    "fetchedAt": "2027-01-15T09:30:00.000Z",
                    "windows": [
                      {
                        "id": "five_hour",
                        "title": "5-hour session",
                        "percent": 5.0
                      }
                    ],
                    "extraUsageEnabled": false
                  }
                }
              }
            }
            """
            let cacheFile = claudock.appendingPathComponent("usage-cache.json")
            try Data(cacheJSON.utf8).write(to: cacheFile)

            let cache = try ClaudockKernel.readUsageCache(home: home.path, now: now)
            XCTAssertEqual(cache.version, 1)
            let alpha = try XCTUnwrap(cache.profiles["Claude Code-credentials-0a1b2c3d"])
            XCTAssertEqual(alpha.reading?.plan, "max20x")
            XCTAssertEqual(alpha.reading?.windows.first?.percent, 42.5)
            XCTAssertEqual(alpha.rateLimits, 2)
            XCTAssertEqual(alpha.retryAt, Date(timeIntervalSince1970: 1_800_000_300))
            XCTAssertNil(cache.profiles["Claude Code-credentials-11111111"])
        }
    }

    func testFetchUsagePassReusesCachedReadingFromSwift() throws {
        try withTempHome { home in
            let claudock = home.appendingPathComponent("Library/Application Support/Claudock", isDirectory: true)
            let workDir = home.appendingPathComponent("work", isDirectory: true)
            try FileManager.default.createDirectory(at: claudock, withIntermediateDirectories: true)
            try FileManager.default.createDirectory(at: workDir, withIntermediateDirectories: true)

            let mainRegistry: [String: Any] = [
                "version": 1,
                "subscriptionOnlyMigration": 1,
                "suppressedCommands": [],
                "suppressedDirectories": [],
                "profiles": [
                    [
                        "command": "claude",
                        "configDirectory": "",
                        "isVertex": false,
                        "discoveryNote": "Needs import",
                        "managed": false,
                        "registryID": UUID().uuidString,
                    ],
                    [
                        "command": "claude-work",
                        "configDirectory": workDir.path,
                        "isVertex": false,
                        "managed": true,
                        "registryID": UUID().uuidString,
                    ],
                ],
            ]
            try JSONSerialization.data(withJSONObject: mainRegistry, options: [.sortedKeys])
                .write(to: claudock.appendingPathComponent("profiles.json"))

            let svc = try ClaudockKernel.serviceName(command: "claude-work", configDirectory: workDir.path)
            let formatter = ISO8601DateFormatter()
            formatter.formatOptions = [.withInternetDateTime, .withFractionalSeconds]
            let fetchedAt = formatter.string(from: Date())
            let cache: [String: Any] = [
                "version": 1,
                "profiles": [
                    svc: [
                        "reading": [
                            "plan": "max5x",
                            "fetchedAt": fetchedAt,
                            "windows": [
                                [
                                    "id": "five_hour",
                                    "title": "5-hour session",
                                    "percent": 17.5,
                                    "resetsAt": "2031-03-04T05:06:07.000Z",
                                ],
                            ],
                            "extraUsageEnabled": false,
                        ],
                    ],
                ],
            ]
            try JSONSerialization.data(withJSONObject: cache, options: [.sortedKeys])
                .write(to: claudock.appendingPathComponent("usage-cache.json"))

            let pass = try ClaudockKernel.fetchUsagePass(
                KernelFetchRequest(home: home.path, maxAgeSecs: 300, lockWaitSecs: 5)
            )
            XCTAssertEqual(pass.profiles.count, 1)
            XCTAssertEqual(pass.profiles[0].name, "work")
            XCTAssertEqual(pass.profiles[0].serviceName, svc)
            XCTAssertEqual(pass.profiles[0].result.kind, "current")
            XCTAssertEqual(pass.profiles[0].result.reading?.plan, "max5x")
            XCTAssertEqual(pass.profiles[0].result.reading?.windows.first?.percent, 17.5)
        }
    }

    func testCorruptRegistryReturnsTypedKernelError() throws {
        try withTempHome { home in
            let claudock = home.appendingPathComponent("Library/Application Support/Claudock", isDirectory: true)
            try FileManager.default.createDirectory(at: claudock, withIntermediateDirectories: true)
            try Data("{not valid json".utf8).write(to: claudock.appendingPathComponent("profiles.json"))

            XCTAssertThrowsError(try ClaudockKernel.listProfiles(home: home.path)) { error in
                let kernelErr = error as? KernelError
                XCTAssertNotNil(kernelErr)
                XCTAssertEqual(kernelErr?.code, "invalid_response")
            }
        }
    }

    func testProfileCRUDAndShellImportThroughFFI() throws {
        try withTempHome { home in
            try withFileCredentialStore(in: home) {
                let sub = try ClaudockKernel.addProfile(name: "work", home: home.path)
                XCTAssertEqual(sub.command, "claude-work")
                XCTAssertTrue(sub.managed)

                let api = try ClaudockKernel.addAPIKeyProfile(
                    name: "console",
                    apiKey: "sk-ant-api03-test_key_123",
                    home: home.path
                )
                XCTAssertEqual(api.authKind, "apiKey")
                XCTAssertTrue(try ClaudockKernel.apiKeyStatus(profile: api, home: home.path).saved)

                let login = try ClaudockKernel.addConsoleLoginProfile(name: "org", home: home.path)
                XCTAssertEqual(login.authKind, "consoleLogin")

                let ep = try ClaudockKernel.addEndpointProfile(
                    name: "deepseek",
                    baseURL: "https://api.deepseek.com/anthropic",
                    model: "deepseek-flash",
                    behavesAs: "claude-sonnet-4-6",
                    apiKey: "ds-live-secret-999",
                    home: home.path
                )
                XCTAssertEqual(ep.authKind, "endpoint")
                XCTAssertTrue(try ClaudockKernel.endpointKeyStatus(profile: ep, home: home.path).saved)

                let vx = try ClaudockKernel.addVertexProfile(
                    name: "gcp",
                    project: "my-gcp-project",
                    region: "us-east5",
                    home: home.path
                )
                XCTAssertEqual(vx.authKind, "vertex")
                XCTAssertEqual(vx.vertex?.project, "my-gcp-project")

                let cx = try ClaudockKernel.addCodexProfile(name: "ops", home: home.path)
                XCTAssertEqual(cx.command, "codex-ops")
                XCTAssertEqual(cx.authKind, "codex")

                // Rename keeps registryID and configDirectory.
                let renamed = try ClaudockKernel.renameProfile(sub, to: "studio", home: home.path)
                XCTAssertEqual(renamed.command, "claude-studio")
                XCTAssertEqual(renamed.registryID, sub.registryID)
                XCTAssertEqual(renamed.configDirectory, sub.configDirectory)

                // Lookup finds saved API key item in file credential store.
                let lookup = try ClaudockKernel.lookupProfileKeychainItems(profile: api, home: home.path)
                XCTAssertEqual(lookup.existing.map(\.kind), ["apiKey"])
                XCTAssertTrue(lookup.unchecked.isEmpty)

                // Remove removes entry while preserving folder.
                try ClaudockKernel.removeProfile(vx, home: home.path)
                XCTAssertTrue(FileManager.default.fileExists(atPath: vx.configDirectory))

                // Shell import picks up newly added .zshrc wrapper.
                let extraDir = home.appendingPathComponent("shell-imported", isDirectory: true)
                try FileManager.default.createDirectory(at: extraDir, withIntermediateDirectories: true)
                let zshrc = "alias claude-shell='CLAUDE_CONFIG_DIR=\(extraDir.path) claude'\n"
                try Data(zshrc.utf8).write(to: home.appendingPathComponent(".zshrc"))
                let imported = try ClaudockKernel.importShellProfiles(home: home.path)
                XCTAssertTrue(imported.contains(where: { $0.command == "claude-shell" }))
            }
        }
    }

    func testSecretsCreditPolicyAndShellIntegrationThroughFFI() throws {
        try withTempHome { home in
            try withFileCredentialStore(in: home) {
                let sub = try ClaudockKernel.addProfile(name: "sub", home: home.path)
                let con = try ClaudockKernel.addConsoleLoginProfile(name: "billing", home: home.path)

                // ConsoleLogin org name + status.
                let state = ["oauthAccount": ["organizationName": "Acme\u{202E} Labs"]]
                let stateData = try JSONSerialization.data(withJSONObject: state)
                try stateData.write(to: URL(fileURLWithPath: con.configDirectory).appendingPathComponent(".claude.json"))
                let conStatus = try ClaudockKernel.consoleLoginStatus(profile: con, home: home.path)
                XCTAssertFalse(conStatus.signedIn)
                XCTAssertEqual(conStatus.organizationName, "Acme Labs")

                // MintToken import -> status -> delete round-trip.
                let mt0 = try ClaudockKernel.mintTokenStatus(profile: sub, home: home.path)
                XCTAssertEqual(mt0.status, "none")
                let future = Date(timeIntervalSince1970: 1_900_000_000)
                let mt1 = try ClaudockKernel.importMintToken(
                    "sk-ant-oat01-ffi_test_token_123",
                    profile: sub,
                    expiresAt: future,
                    home: home.path
                )
                XCTAssertEqual(mt1.status, "pasted-unverified")
                let mt2 = try ClaudockKernel.mintTokenStatus(profile: sub, home: home.path)
                XCTAssertEqual(mt2.status, "pasted-unverified")
                let del = try ClaudockKernel.deleteMintToken(profile: sub, home: home.path)
                XCTAssertTrue(del.deleted)
                XCTAssertEqual(try ClaudockKernel.mintTokenStatus(profile: sub, home: home.path).status, "none")

                // Credit ledger get nil -> set -> get round-trip.
                XCTAssertNil(try ClaudockKernel.getCreditStatus(profile: con, home: home.path))
                let setCredit = try ClaudockKernel.setCreditBalance("187.42", profile: con, home: home.path)
                XCTAssertEqual(setCredit.balanceText, "$187.42")
                XCTAssertEqual(setCredit.usageWindow, "Credit · $187.42 of $187.42 left")
                XCTAssertFalse(setCredit.isLow)
                let gotCredit = try XCTUnwrap(try ClaudockKernel.getCreditStatus(profile: con, home: home.path))
                XCTAssertEqual(gotCredit.leftText, "$187.42")

                // Policy round-trip (isolated plist under temp home).
                XCTAssertFalse(try ClaudockKernel.isInferenceTokenRequired(home: home.path))
                try ClaudockKernel.setInferenceTokenRequired(true, home: home.path)
                XCTAssertTrue(try ClaudockKernel.isInferenceTokenRequired(home: home.path))
                try ClaudockKernel.setInferenceTokenRequired(false, home: home.path)
                XCTAssertFalse(try ClaudockKernel.isInferenceTokenRequired(home: home.path))

                // Shell integration enable -> status -> upgrade -> disable round-trip.
                let fakeCLI = home.appendingPathComponent("claudock-bin")
                try Data("#!/bin/sh\nexit 0\n".utf8).write(to: fakeCLI)
                try FileManager.default.setAttributes([.posixPermissions: 0o755], ofItemAtPath: fakeCLI.path)
                XCTAssertFalse(try ClaudockKernel.shellStatus(home: home.path))
                try ClaudockKernel.shellEnable(cliPath: fakeCLI.path, home: home.path)
                XCTAssertTrue(try ClaudockKernel.shellStatus(home: home.path))
                XCTAssertFalse(try ClaudockKernel.shellUpgradeIfEnabled(home: home.path))
                try ClaudockKernel.shellDisable(home: home.path)
                XCTAssertFalse(try ClaudockKernel.shellStatus(home: home.path))
            }
        }
    }

    func testClaudeExecutableAndLaunchScriptThroughFFI() throws {
        try withTempHome { home in
            let fakeClaude = home.appendingPathComponent("fake-claude")
            try Data("#!/bin/sh\nexit 0\n".utf8).write(to: fakeClaude)
            try FileManager.default.setAttributes([.posixPermissions: 0o755], ofItemAtPath: fakeClaude.path)

            let found = try ClaudockKernel.findClaudeExecutable(
                home: home.path,
                pathEnv: "/nonexistent",
                customPath: fakeClaude.path
            )
            XCTAssertEqual(found, fakeClaude.path)

            let profile = try ClaudockKernel.addProfile(name: "studio", home: home.path)
            let script = try ClaudockKernel.launchScript(
                profile: profile,
                executable: "/usr/local/bin/claudock",
                arguments: ["launch-bound", profile.registryID ?? "id", "Claude Code-credentials", "run", "--", "--resume", "abc"],
                workingDirectory: home.path
            )
            XCTAssertTrue(script.hasPrefix("#!/bin/zsh\n"))
            XCTAssertTrue(script.contains("-u 'ANTHROPIC_API_KEY'"))
            XCTAssertTrue(script.contains("CLAUDE_CONFIG_DIR=\(profile.configDirectory)"))
            XCTAssertTrue(script.contains("'--resume' 'abc'"))
        }
    }

    func testAnalyticsMintFlowCredentialDetailsAndReadAccountThroughFFI() async throws {
        try withTempHome { home in
            try withFileCredentialStore(in: home) {
                let added = try ProfileManager.add(name: "alpha", home: home.path)
                let cfgURL = URL(fileURLWithPath: added.configDirectory, isDirectory: true)
                let acctUUID = UUID().uuidString.lowercased()
                let orgUUID = UUID().uuidString.lowercased()
                let stateObj: [String: Any] = [
                    "oauthAccount": [
                        "emailAddress": "alpha@example.test",
                        "accountUuid": acctUUID,
                        "organizationUuid": orgUUID,
                    ],
                ]
                try JSONSerialization.data(withJSONObject: stateObj)
                    .write(to: cfgURL.appendingPathComponent(".claude.json"))

                // CredentialStore.details returns email without touching tokens.
                let details = CredentialStore.details(for: added, includePlan: false, home: home.path)
                XCTAssertEqual(details.email, "alpha@example.test")
                XCTAssertNil(details.plan)

                // MintTokenFlow start generates PKCE authorization URL.
                let flow = try MintTokenFlow(profile: added, home: home.path)
                XCTAssertEqual(flow.authorizationURL.host, "claude.com")
                XCTAssertTrue(flow.authorizationURL.absoluteString.contains("scope=user%3Ainference"))
                XCTAssertTrue(flow.authorizationURL.absoluteString.contains("code_challenge_method=S256"))

                // SessionAnalytics + incremental cache round-trip through FFI.
                let projects = cfgURL.appendingPathComponent("projects/-Users-tester-proj", isDirectory: true)
                try FileManager.default.createDirectory(at: projects, withIntermediateDirectories: true)
                let sessionURL = projects.appendingPathComponent("11111111-1111-4111-8111-111111111111.jsonl")
                let now = ISO8601DateFormatter().date(from: "2026-09-08T12:00:00Z")!
                let since = now.addingTimeInterval(-6 * 86_400)
                let record: [String: Any] = [
                    "type": "assistant",
                    "timestamp": "2026-09-08T11:30:00Z",
                    "cwd": "/Users/tester/proj",
                    "message": [
                        "id": "msg-swift-1",
                        "usage": [
                            "input_tokens": 120,
                            "output_tokens": 30,
                            "cache_read_input_tokens": 40,
                            "cache_creation_input_tokens": 10,
                        ],
                    ],
                ]
                let line = String(decoding: try JSONSerialization.data(withJSONObject: record), as: UTF8.self) + "\n"
                try Data(line.utf8).write(to: sessionURL)

                let cacheURL = home.appendingPathComponent("cache/analytics.json")
                let cache = SessionAnalyticsCache(url: cacheURL, writeInterval: 0)
                let snap1 = SessionAnalytics.scan(
                    profiles: [added],
                    since: since,
                    now: now,
                    cache: cache,
                    home: home.path,
                    tzOffsetSecs: 0
                )
                XCTAssertFalse(snap1.truncated)
                XCTAssertEqual(snap1.totals, TokenTotals(input: 120, output: 30, cacheRead: 40, cacheWrite: 10))
                XCTAssertEqual(snap1.totals.total, 200)
                XCTAssertEqual(snap1.scannedFiles, 1)
                XCTAssertEqual(snap1.eligibleFiles, 1)
                XCTAssertEqual(snap1.daily.count, 7)
                XCTAssertEqual(snap1.daily.last?.tokens, 200)
                XCTAssertTrue(FileManager.default.fileExists(atPath: cacheURL.path))

                let snap2 = SessionAnalytics.scan(
                    profiles: [added],
                    since: since,
                    now: now,
                    cache: cache,
                    home: home.path,
                    tzOffsetSecs: 0
                )
                XCTAssertEqual(snap2, snap1)
                XCTAssertLessThan(cache.lastReadBytes, 128)

                // UsageFetcher.readAccount + APICreditStore + AccountAvailability.
                let con = try ProfileManager.addConsoleLoginProfile(name: "team", home: home.path)
                _ = try APICreditStore.setBalance(Decimal(100), profile: con, home: home.path)
                let fetcher = UsageFetcher(home: home.path, lockWait: 2)
                let reading = fetcher.readAccount(con, maxAge: 0, renew: true)
                fetcher.finish()
                XCTAssertEqual(reading.credit?.balanceText, "$100.00")
                XCTAssertEqual(
                    AccountAvailability.classify(profile: con, snapshot: nil, error: nil, credit: reading.credit, now: now),
                    .available
                )
            }
        }
    }

    func testSyncSharedProfilesThroughFFI() throws {
        try withTempHome { home in
            try withFileCredentialStore(in: home) {
                let alpha = try ProfileManager.add(name: "alpha", home: home.path)
                let beta = try ProfileManager.add(name: "beta", home: home.path)

                let alphaURL = URL(fileURLWithPath: alpha.configDirectory, isDirectory: true)
                let betaURL = URL(fileURLWithPath: beta.configDirectory, isDirectory: true)
                let alphaState: [String: Any] = [
                    "oauthAccount": ["emailAddress": "alpha@fixture.test"],
                    "theme": "dark",
                    "mcpServers": ["linear": ["command": "npx", "args": ["linear-mcp"]]],
                ]
                let betaState: [String: Any] = [
                    "oauthAccount": ["emailAddress": "beta@fixture.test"],
                ]
                try JSONSerialization.data(withJSONObject: alphaState)
                    .write(to: alphaURL.appendingPathComponent(".claude.json"))
                try JSONSerialization.data(withJSONObject: betaState)
                    .write(to: betaURL.appendingPathComponent(".claude.json"))

                // Add a custom shared file in ~/.claude after profiles were created.
                let customFile = home.appendingPathComponent(".claude/custom-shared.txt")
                try Data("hello\n".utf8).write(to: customFile)

                let dry = try ClaudockKernel.syncSharedProfiles(
                    home: home.path,
                    dryRun: true,
                    syncMcpOAuth: false
                )
                XCTAssertTrue(dry.dryRun)
                XCTAssertEqual(dry.profilesScanned, 3)
                XCTAssertEqual(dry.linksCreated, 2)
                XCTAssertGreaterThanOrEqual(dry.claudeJsonUpdated, 2)
                XCTAssertFalse(FileManager.default.fileExists(atPath: betaURL.appendingPathComponent("custom-shared.txt").path))

                let live = try ProfileManager.syncSharedProfiles(
                    home: home.path,
                    dryRun: false,
                    syncMcpOAuth: false
                )
                XCTAssertFalse(live.dryRun)
                XCTAssertEqual(live.profilesScanned, 3)
                XCTAssertEqual(live.linksCreated, 2)
                XCTAssertGreaterThanOrEqual(live.claudeJsonUpdated, 2)
                XCTAssertTrue(live.warnings.isEmpty)

                // Verify beta got custom-shared.txt and shared settings while preserving oauthAccount.
                XCTAssertEqual(
                    try String(contentsOf: betaURL.appendingPathComponent("custom-shared.txt"), encoding: .utf8),
                    "hello\n"
                )
                let betaAfterData = try Data(contentsOf: betaURL.appendingPathComponent(".claude.json"))
                let betaAfter = try XCTUnwrap(
                    try JSONSerialization.jsonObject(with: betaAfterData) as? [String: Any]
                )
                XCTAssertEqual((betaAfter["oauthAccount"] as? [String: Any])?["emailAddress"] as? String, "beta@fixture.test")
                XCTAssertEqual(betaAfter["theme"] as? String, "dark")
                XCTAssertEqual(
                    ((betaAfter["mcpServers"] as? [String: Any])?["linear"] as? [String: Any])?["command"] as? String,
                    "npx"
                )

                // Second sync is idempotent.
                let again = try ProfileManager.syncSharedProfiles(
                    home: home.path,
                    dryRun: false,
                    syncMcpOAuth: false
                )
                XCTAssertEqual(again.linksCreated, 0)
                XCTAssertEqual(again.claudeJsonUpdated, 0)
            }
        }
    }

    func testReadAccountReportsHasInferenceTokenForSignInFailuresThroughFFI() throws {
        try withTempHome { home in
            try withFileCredentialStore(in: home) {
                let sub = try ProfileManager.add(name: "tokenonly", home: home.path)
                let cfgURL = URL(fileURLWithPath: sub.configDirectory, isDirectory: true)
                let acctUUID = UUID().uuidString.lowercased()
                let orgUUID = UUID().uuidString.lowercased()
                let now = Date()
                let fetcher = UsageFetcher(home: home.path, lockWait: 2)
                defer { fetcher.finish() }

                // 1. No OAuth credentials and no inference token -> hasInferenceToken == false -> .attention.
                let readingNone = fetcher.readAccount(sub, maxAge: 0, renew: false)
                XCTAssertEqual(readingNone.usage, .failed(.noCredentials))
                XCTAssertFalse(readingNone.hasInferenceToken)
                XCTAssertEqual(
                    AccountAvailability.classify(
                        profile: sub,
                        snapshot: nil,
                        error: .noCredentials,
                        credit: nil,
                        hasInferenceToken: readingNone.hasInferenceToken,
                        now: now
                    ),
                    .attention
                )

                // 2. Active pasted-unverified inference token -> hasInferenceToken == true -> .untracked.
                _ = try MintTokenStore.importToken(
                    raw: "sk-ant-oat01-ffi_inference_only_token_1",
                    profile: sub,
                    expiresAt: now.addingTimeInterval(3600),
                    home: home.path
                )
                let readingImported = fetcher.readAccount(sub, maxAge: 0, renew: false)
                XCTAssertEqual(readingImported.usage, .failed(.noCredentials))
                XCTAssertTrue(readingImported.hasInferenceToken)
                XCTAssertEqual(
                    AccountAvailability.classify(
                        profile: sub,
                        snapshot: nil,
                        error: .noCredentials,
                        credit: nil,
                        hasInferenceToken: readingImported.hasInferenceToken,
                        now: now
                    ),
                    .untracked
                )

                // 3. Expired inference token -> hasInferenceToken == false -> .attention.
                _ = try MintTokenStore.importToken(
                    raw: "sk-ant-oat01-ffi_expired_token_2",
                    profile: sub,
                    expiresAt: now.addingTimeInterval(-60),
                    home: home.path
                )
                let readingExpired = fetcher.readAccount(sub, maxAge: 0, renew: false)
                XCTAssertEqual(readingExpired.usage, .failed(.noCredentials))
                XCTAssertFalse(readingExpired.hasInferenceToken)
                XCTAssertEqual(
                    AccountAvailability.classify(
                        profile: sub,
                        snapshot: nil,
                        error: .noCredentials,
                        credit: nil,
                        hasInferenceToken: readingExpired.hasInferenceToken,
                        now: now
                    ),
                    .attention
                )

                // 4. Mismatched account identity -> hasInferenceToken == false -> .attention.
                let state1: [String: Any] = [
                    "oauthAccount": ["accountUuid": acctUUID, "organizationUuid": orgUUID],
                ]
                try JSONSerialization.data(withJSONObject: state1)
                    .write(to: cfgURL.appendingPathComponent(".claude.json"))
                _ = try MintTokenStore.importToken(
                    raw: "sk-ant-oat01-ffi_bound_token_3",
                    profile: sub,
                    expiresAt: now.addingTimeInterval(3600),
                    home: home.path
                )
                let otherState: [String: Any] = [
                    "oauthAccount": [
                        "accountUuid": UUID().uuidString.lowercased(),
                        "organizationUuid": orgUUID,
                    ],
                ]
                try JSONSerialization.data(withJSONObject: otherState)
                    .write(to: cfgURL.appendingPathComponent(".claude.json"))
                let readingMismatch = fetcher.readAccount(sub, maxAge: 0, renew: false)
                XCTAssertEqual(readingMismatch.usage, .failed(.noCredentials))
                XCTAssertFalse(readingMismatch.hasInferenceToken)

                // 5. Restore matching account identity + write fresh usage cache -> Current reading skips lookup (false).
                try JSONSerialization.data(withJSONObject: state1)
                    .write(to: cfgURL.appendingPathComponent(".claude.json"))
                let readingRestored = fetcher.readAccount(sub, maxAge: 0, renew: false)
                XCTAssertTrue(readingRestored.hasInferenceToken)

                let claudock = home.appendingPathComponent("Library/Application Support/Claudock", isDirectory: true)
                let svc = CredentialStore.serviceName(for: sub)
                let fmt = ISO8601DateFormatter()
                fmt.formatOptions = [.withInternetDateTime, .withFractionalSeconds]
                let cache: [String: Any] = [
                    "version": 1,
                    "profiles": [
                        svc: [
                            "reading": [
                                "plan": "max20x",
                                "fetchedAt": fmt.string(from: now),
                                "windows": [[
                                    "id": "five_hour",
                                    "title": "5-hour session",
                                    "percent": 25.0,
                                    "resetsAt": "2031-03-04T05:06:07.000Z",
                                ]],
                                "extraUsageEnabled": false,
                            ],
                        ],
                    ],
                ]
                try JSONSerialization.data(withJSONObject: cache, options: [.sortedKeys])
                    .write(to: claudock.appendingPathComponent("usage-cache.json"))
                let readingHealthy = fetcher.readAccount(sub, maxAge: 300, renew: false)
                guard case .current(let live)? = readingHealthy.usage else {
                    XCTFail("expected current cached reading")
                    return
                }
                XCTAssertFalse(readingHealthy.hasInferenceToken)
                XCTAssertEqual(
                    AccountAvailability.classify(
                        profile: sub,
                        snapshot: live.snapshot,
                        error: nil,
                        credit: nil,
                        hasInferenceToken: readingHealthy.hasInferenceToken,
                        now: now
                    ),
                    .available
                )
            }
        }
    }
}
