import Foundation
import Darwin
import XCTest
@testable import UsageCore

final class CredentialPersistenceTests: XCTestCase {
    private let original = Data(#"{"claudeAiOauth":{"accessToken":"fixture-old-access","refreshToken":"fixture-old-refresh","expiresAt":1789000000000,"scopes":["user:profile"],"unknownOauthField":{"preserve":true}},"otherProvider":{"keep":"synthetic"},"unknownRoot":[1,2]}"#.utf8)
    private let renewed = Data(#"{"claudeAiOauth":{"accessToken":"fixture-new-access","refreshToken":"fixture-new-refresh","expiresAt":1789003600000,"scopes":["user:profile"],"unknownOauthField":{"preserve":true}},"otherProvider":{"keep":"synthetic"},"unknownRoot":[1,2]}"#.utf8)

    private func fixture(_ action: (Profile, URL) throws -> Void) throws {
        let directory = FileManager.default.temporaryDirectory.appendingPathComponent("claudock-credential-fixture-\(UUID().uuidString)")
        try FileManager.default.createDirectory(at: directory, withIntermediateDirectories: true, attributes: [.posixPermissions: 0o700])
        defer { try? FileManager.default.removeItem(at: directory) }
        let file = directory.appendingPathComponent(".credentials.json")
        try original.write(to: file)
        XCTAssertEqual(chmod(file.path, 0o640), 0)
        try action(Profile(command: "claude-fixture", configDirectory: directory.path), file)
    }

    private func readFile(_ profile: Profile) throws -> StoredCredentials {
        try CredentialStore.readStored(profile: profile, securityRead: { _ in (Data(), 44) })
    }

    private func info(_ url: URL) throws -> stat {
        var value = stat()
        guard lstat(url.path, &value) == 0 else { throw NSError(domain: NSPOSIXErrorDomain, code: Int(errno)) }
        return value
    }

    private func runSecurity(_ arguments: [String]) throws -> (data: Data, status: Int32) {
        let process = Process()
        let output = Pipe()
        process.executableURL = URL(fileURLWithPath: "/usr/bin/security")
        process.arguments = arguments
        process.standardOutput = output
        process.standardError = FileHandle.nullDevice
        try process.run()
        let data = output.fileHandleForReading.readDataToEndOfFile()
        process.waitUntilExit()
        return (data, process.terminationStatus)
    }

    // MARK: Real Keychain, isolated in a temporary keychain file. Nothing below reads or writes the login Keychain.

    private struct TemporaryKeychain {
        let path: String, profile: Profile, service: String, account: String, password: String
    }

    @discardableResult
    private func requireSecurity(_ arguments: [String]) throws -> Data {
        let result = try runSecurity(arguments)
        guard result.status == 0 else { throw NSError(domain: "security \(arguments.first ?? "")", code: Int(result.status)) }
        return result.data
    }

    private func hex(_ data: Data) -> String { data.map { String(format: "%02x", $0) }.joined() }

    /// A private `.keychain-db` that holds one `Claude Code-credentials-<hash>` item added through
    /// `/usr/bin/security`, as Claude Code does (default ACL, `security` trusted). Always deleted again.
    private func withTemporaryKeychain<T>(seed: Data? = nil,
                                          _ body: (TemporaryKeychain) async throws -> T) async throws -> T {
        let root = FileManager.default.temporaryDirectory.appendingPathComponent("claudock-keychain-e2e-\(UUID().uuidString)")
        let config = root.appendingPathComponent("account", isDirectory: true)
        try FileManager.default.createDirectory(at: config, withIntermediateDirectories: true,
                                                 attributes: [.posixPermissions: 0o700])
        let profile = Profile(command: "claude-fixture", configDirectory: config.path)
        let keychain = TemporaryKeychain(path: root.appendingPathComponent("isolated.keychain-db").path, profile: profile,
                                         service: CredentialStore.serviceName(for: profile), account: NSUserName(),
                                         password: UUID().uuidString)
        defer {
            _ = try? runSecurity(["delete-keychain", keychain.path])
            try? FileManager.default.removeItem(at: root)
        }
        let initial = try seed ?? credentialDocument(size: 2_107)
        try requireSecurity(["create-keychain", "-p", keychain.password, keychain.path])
        try requireSecurity(["unlock-keychain", "-p", keychain.password, keychain.path])
        try requireSecurity(["add-generic-password", "-a", keychain.account, "-s", keychain.service,
                             "-X", hex(initial), keychain.path])
        return try await body(keychain)
    }

    /// Exactly `size` bytes of credential JSON with a large `mcpOAuth` entry, like profiles that use several MCP servers.
    private func credentialDocument(size: Int, access: String = "fixture-old-access", refresh: String = "fixture-old-refresh",
                                    note: String? = nil) throws -> Data {
        func build(padding: Int) throws -> Data {
            var server: [String: Any] = ["token": String(repeating: "x", count: padding)]
            if let note { server["note"] = note }
            return try JSONSerialization.data(withJSONObject: [
                "claudeAiOauth": ["accessToken": access, "refreshToken": refresh,
                                  "expiresAt": 1_789_000_000_000, "scopes": ["user:profile"]],
                "mcpOAuth": ["fixture-server": server]
            ], options: [.sortedKeys])
        }
        let data = try build(padding: size - build(padding: 0).count)
        XCTAssertEqual(data.count, size)
        return data
    }

    private func read(_ keychain: TemporaryKeychain) throws -> StoredCredentials {
        try CredentialStore.readStored(profile: keychain.profile, account: keychain.account, keychainPath: keychain.path)
    }

    private func write(_ data: Data, replacing record: StoredCredentials, in keychain: TemporaryKeychain) throws {
        try CredentialStore.writeStored(data, replacing: record, account: keychain.account, keychainPath: keychain.path)
    }

    private func persistentRef(_ keychain: TemporaryKeychain) throws -> Data {
        try CredentialStore.existingKeychainIdentity(service: keychain.service, account: keychain.account,
                                                     keychainPath: keychain.path)
    }

    /// What Claude Code gets from `security find-generic-password -w`: the value and one newline, or hex.
    private func printedValue(_ keychain: TemporaryKeychain) throws -> (data: Data, status: Int32) {
        try runSecurity(["find-generic-password", "-a", keychain.account, "-s", keychain.service, "-w", keychain.path])
    }

    /// The item's access list as `security dump-keychain -a` prints it; the item is the keychain's only one.
    private func accessList(_ keychain: TemporaryKeychain) throws -> String {
        let dump = String(decoding: try requireSecurity(["dump-keychain", "-a", keychain.path]), as: UTF8.self)
        return String(dump[try XCTUnwrap(dump.range(of: "\naccess:")).upperBound...])
    }

    /// Runs the real refresher (preflight write, exchange, merge, Keychain write, readback) against the temporary
    /// keychain. Only the OAuth HTTP exchange, an unreachable third party, is replaced.
    private func refresh(through keychain: TemporaryKeychain) async throws -> (credentials: Credentials, writes: Int, exchanges: Int) {
        let previous = try read(keychain).credentials
        let renewal = try OAuthRefreshResult.parse(
            Data(#"{"access_token":"fixture-new-access","refresh_token":"fixture-new-refresh","expires_in":3600,"scope":"user:profile"}"#.utf8),
            previous: previous, now: Date(timeIntervalSince1970: 1_800_000_000))
        var writes = 0, exchanges = 0
        let refresher = CredentialRefresher(dependencies: RefreshDependencies(
            read: { try CredentialStore.readStored(profile: $0, account: keychain.account, keychainPath: keychain.path) },
            write: { data, expected in
                writes += 1
                try CredentialStore.writeStored(data, replacing: expected, account: keychain.account, keychainPath: keychain.path)
            },
            exchange: { _ in
                exchanges += 1
                return renewal
            }))
        let refreshed = try await refresher.refresh(profile: keychain.profile, previous: previous)
        return (refreshed, writes, exchanges)
    }

    func testKeychainUpdatesAcrossAllThreeTiersKeepIdentityAndAccessList() async throws {
        try await withTemporaryKeychain { keychain in
            var record = try read(keychain)
            XCTAssertEqual(record.data.count, 2_107)
            let ref = try persistentRef(keychain), access = try accessList(keychain)
            XCTAssertTrue(access.contains("/usr/bin/security"), access)
            let cases: [(size: Int, expectedTier: String)] = [
                (500, "stdinHex"),
                (2_107, "stdinPlain"),
                (50_000, "argvHex"),
                (131_072, "argvHex")
            ]
            for (index, item) in cases.enumerated() {
                let updated = try credentialDocument(size: item.size, access: "fixture-access-\(index)", refresh: "fixture-refresh-\(index)")
                let plan = try CredentialStore.securityWritePlan(updated, account: keychain.account, service: keychain.service,
                                                                 keychainPath: keychain.path)
                switch (item.expectedTier, plan) {
                case ("stdinHex", .stdinHex(let cmd)): XCTAssertLessThanOrEqual(cmd.count, 4_032)
                case ("stdinPlain", .stdinPlain(let cmd)): XCTAssertLessThanOrEqual(cmd.count, 4_032)
                case ("argvHex", .argvHex(let args)): XCTAssertEqual(args.last, keychain.path)
                default: XCTFail("Expected tier \(item.expectedTier) for size \(item.size), got \(plan)")
                }
                try write(updated, replacing: record, in: keychain)
                XCTAssertEqual(try persistentRef(keychain), ref)
                XCTAssertEqual(try accessList(keychain), access)
                let printed = try printedValue(keychain)
                XCTAssertEqual(printed.status, 0)
                XCTAssertEqual(printed.data, updated + Data([10]))
                record = try read(keychain)
                XCTAssertEqual(record.data, updated)
            }
        }
    }

    func testSecurityWritePlanSelectsTiersAndEnforcesLimitsAndSelectors() throws {
        let account = "fixture-user"
        let service = "Claude Code-credentials-01234567"
        let path = "/tmp/isolated.keychain-db"

        // Tier 1: small payload (~500B) uses `security -i` with `-X "<hex>"`
        let small = try credentialDocument(size: 500)
        guard case .stdinHex(let smallCmd) = try CredentialStore.securityWritePlan(small, account: account, service: service) else {
            return XCTFail("Expected Tier 1 .stdinHex for 500B payload")
        }
        XCTAssertLessThanOrEqual(smallCmd.count, 4_032)
        XCTAssertEqual(String(decoding: smallCmd, as: UTF8.self),
                       "add-generic-password -U -a \"\(account)\" -s \"\(service)\" -X \"\(hex(small))\"\n")

        // Tier 1 also handles non-ASCII bytes when they fit within 4,032B
        let smallUnicode = try credentialDocument(size: 500, note: "採樣🌿")
        guard case .stdinHex(let smallUnicodeCmd) = try CredentialStore.securityWritePlan(smallUnicode, account: account, service: service, keychainPath: path) else {
            return XCTFail("Expected Tier 1 .stdinHex for 500B Unicode payload")
        }
        XCTAssertLessThanOrEqual(smallUnicodeCmd.count, 4_032)
        XCTAssertTrue(String(decoding: smallUnicodeCmd, as: UTF8.self).hasSuffix("\" \"\(path)\"\n"))

        // Exact Tier 1 / Tier 2 boundary (4,032B command)
        let tier1Overhead = "add-generic-password -U -a \"\(account)\" -s \"\(service)\" -X \"\"\n".utf8.count
        let maxTier1Raw = (4_032 - tier1Overhead) / 2
        let atTier1Cap = Data(repeating: UInt8(ascii: "a"), count: maxTier1Raw)
        guard case .stdinHex(let tier1CapCmd) = try CredentialStore.securityWritePlan(atTier1Cap, account: account, service: service) else {
            return XCTFail("Expected Tier 1 at exact cap")
        }
        XCTAssertLessThanOrEqual(tier1CapCmd.count, 4_032)
        let overTier1Cap = Data(repeating: UInt8(ascii: "a"), count: maxTier1Raw + 1)
        guard case .stdinPlain(let justTier2Cmd) = try CredentialStore.securityWritePlan(overTier1Cap, account: account, service: service) else {
            return XCTFail("Expected Tier 2 immediately above Tier 1 cap")
        }
        XCTAssertLessThanOrEqual(justTier2Cmd.count, 4_032)

        // Tier 2: medium printable-ASCII payload (2,107B) uses `security -i` with `-w "<escaped>"` (no argv secrets)
        let medium = try credentialDocument(size: 2_107)
        guard case .stdinPlain(let mediumCmd) = try CredentialStore.securityWritePlan(medium, account: account, service: service) else {
            return XCTFail("Expected Tier 2 .stdinPlain for 2,107B printable ASCII payload")
        }
        XCTAssertLessThanOrEqual(mediumCmd.count, 4_032)
        let mediumText = String(decoding: mediumCmd, as: UTF8.self)
        XCTAssertTrue(mediumText.hasPrefix("add-generic-password -U -a \"\(account)\" -s \"\(service)\" -w \""))
        XCTAssertTrue(mediumText.hasSuffix("\"\n"))

        // Exact Tier 2 / Tier 3 boundary, including escaping growth for `"` and `\`
        let tier2Overhead = "add-generic-password -U -a \"\(account)\" -s \"\(service)\" -w \"\"\n".utf8.count
        let maxTier2Escaped = 4_032 - tier2Overhead
        let atTier2Cap = Data(repeating: UInt8(ascii: "a"), count: maxTier2Escaped)
        guard case .stdinPlain(let tier2CapCmd) = try CredentialStore.securityWritePlan(atTier2Cap, account: account, service: service) else {
            return XCTFail("Expected Tier 2 at exact 4,032B command cap")
        }
        XCTAssertEqual(tier2CapCmd.count, 4_032)
        let pushedOverByEscape = Data(repeating: UInt8(ascii: "a"), count: maxTier2Escaped - 1) + Data([UInt8(ascii: "\"")])
        guard case .argvHex = try CredentialStore.securityWritePlan(pushedOverByEscape, account: account, service: service) else {
            return XCTFail("Expected Tier 3 when escaping pushes command to 4,033B")
        }

        // Non-ASCII and control-byte payloads above Tier 1 skip Tier 2 and use Tier 3 cleanly
        let mediumUnicode = try credentialDocument(size: 2_107, note: "採樣🌿")
        guard case .argvHex(let unicodeArgs) = try CredentialStore.securityWritePlan(mediumUnicode, account: account, service: service) else {
            return XCTFail("Expected Tier 3 .argvHex for 2,107B non-ASCII payload")
        }
        XCTAssertEqual(unicodeArgs, ["add-generic-password", "-U", "-a", account, "-s", service, "-X", hex(mediumUnicode)])

        for nonPrintableByte: UInt8 in [0x0A, 0x09, 0x1F, 0x7F] {
            let payload = Data(repeating: UInt8(ascii: "a"), count: 2_106) + Data([nonPrintableByte])
            guard case .argvHex = try CredentialStore.securityWritePlan(payload, account: account, service: service) else {
                return XCTFail("Expected Tier 3 for non-printable byte 0x\(String(nonPrintableByte, radix: 16))")
            }
        }

        // Tier 3: large payloads (50,000B and exact 131,072B cap)
        for size in [50_000, 131_072] {
            let large = try credentialDocument(size: size)
            guard case .argvHex(let args) = try CredentialStore.securityWritePlan(large, account: account, service: service, keychainPath: path) else {
                return XCTFail("Expected Tier 3 .argvHex for \(size)B payload")
            }
            XCTAssertEqual(args, ["add-generic-password", "-U", "-a", account, "-s", service, "-X", hex(large), path])
        }

        // Above 128 KiB cap is rejected cleanly
        let tooLarge = Data(repeating: UInt8(ascii: "a"), count: 131_073)
        XCTAssertThrowsError(try CredentialStore.securityWritePlan(tooLarge, account: account, service: service)) {
            XCTAssertEqual($0 as? MonitorError, .credentialWriteFailed)
        }

        // Invalid keychainPath values are rejected
        for invalidPath in ["", "relative.keychain-db", "/tmp/a\0b", "/tmp/a\nb", "/tmp/a\rb", "/tmp/a\"b", "/tmp/a\\b", "/tmp/a\u{7f}b"] {
            XCTAssertThrowsError(try CredentialStore.securityWritePlan(small, account: account, service: service, keychainPath: invalidPath)) {
                XCTAssertEqual($0 as? MonitorError, .credentialWriteFailed)
            }
        }
    }

    func testTier2PrintableAsciiRoundTripsAllCharactersByteForByteThroughRealSecurityStdin() async throws {
        try await withTemporaryKeychain { keychain in
            let record = try read(keychain)
            let ref = try persistentRef(keychain), access = try accessList(keychain)
            let allPrintableAscii = String(bytes: Array(UInt8(0x20)...UInt8(0x7E)), encoding: .ascii)!
            let tricky = allPrintableAscii + #" \" \\ \n \t \u0041 -x --flag $HOME `id` 'single' ; # ! ~ | & > <"#
            let payload = try credentialDocument(size: 2_300, access: "fixture-tier2-access",
                                                 refresh: "fixture-tier2-refresh", note: tricky)
            XCTAssertEqual(Set(payload), Set(UInt8(0x20)...UInt8(0x7E)), "payload must cover every printable ASCII byte 0x20...0x7E")
            guard case .stdinPlain(let command) = try CredentialStore.securityWritePlan(payload, account: keychain.account,
                                                                                        service: keychain.service,
                                                                                        keychainPath: keychain.path) else {
                return XCTFail("Expected Tier 2 .stdinPlain for 2,300B printable ASCII payload")
            }
            XCTAssertLessThanOrEqual(command.count, 4_032)

            try write(payload, replacing: record, in: keychain)
            XCTAssertEqual(try persistentRef(keychain), ref)
            XCTAssertEqual(try accessList(keychain), access)
            let printed = try printedValue(keychain)
            XCTAssertEqual(printed.status, 0)
            XCTAssertEqual(printed.data, payload + Data([10]))
            let saved = try read(keychain)
            XCTAssertEqual(saved.data, payload)
            let root = try XCTUnwrap(JSONSerialization.jsonObject(with: saved.data) as? [String: Any])
            let server = try XCTUnwrap((root["mcpOAuth"] as? [String: Any])?["fixture-server"] as? [String: Any])
            XCTAssertEqual(server["note"] as? String, tricky)
        }
    }

    func testPreflightWriteOfALargeKeychainCredentialSucceedsAndLeavesTheItemUntouched() async throws {
        try await withTemporaryKeychain { keychain in
            let record = try read(keychain)
            XCTAssertGreaterThan(record.data.count, 2_016)
            let ref = try persistentRef(keychain), access = try accessList(keychain)
            try write(record.data, replacing: record, in: keychain)
            XCTAssertEqual(try persistentRef(keychain), ref)
            XCTAssertEqual(try accessList(keychain), access)
            XCTAssertEqual(try printedValue(keychain).data, record.data + Data([10]))
        }
    }

    func testDeletedKeychainItemIsReportedAndNeverRecreated() async throws {
        try await withTemporaryKeychain { keychain in
            let record = try read(keychain)
            let updated = try credentialDocument(size: 2_107, access: "fixture-new-access", refresh: "fixture-new-refresh")
            try requireSecurity(["delete-generic-password", "-a", keychain.account, "-s", keychain.service, keychain.path])
            XCTAssertThrowsError(try write(updated, replacing: record, in: keychain)) {
                XCTAssertEqual($0 as? MonitorError, .credentialChanged)
            }
            XCTAssertEqual(try printedValue(keychain).status, 44)
            XCTAssertThrowsError(try persistentRef(keychain)) {
                XCTAssertEqual($0 as? MonitorError, .credentialChanged)
            }
        }
    }

    func testExternallyModifiedKeychainItemIsReportedAndPreserved() async throws {
        try await withTemporaryKeychain { keychain in
            let record = try read(keychain)
            let external = try credentialDocument(size: 2_300, access: "fixture-external-access", refresh: "fixture-external-refresh")
            try requireSecurity(["add-generic-password", "-U", "-a", keychain.account, "-s", keychain.service,
                                 "-X", hex(external), keychain.path])
            let updated = try credentialDocument(size: 2_107, access: "fixture-new-access", refresh: "fixture-new-refresh")
            XCTAssertThrowsError(try write(updated, replacing: record, in: keychain)) {
                XCTAssertEqual($0 as? MonitorError, .credentialChanged)
            }
            XCTAssertEqual(try printedValue(keychain).data, external + Data([10]))
        }
    }

    func testLockedKeychainFailsQuicklyAndLeavesTheItemUnchanged() async throws {
        try await withTemporaryKeychain { keychain in
            let record = try read(keychain)
            let updated = try credentialDocument(size: 2_107, access: "fixture-new-access", refresh: "fixture-new-refresh")
            try requireSecurity(["lock-keychain", keychain.path])
            let started = Date()
            XCTAssertThrowsError(try write(updated, replacing: record, in: keychain)) {
                XCTAssertEqual($0 as? MonitorError, .credentialWriteFailed)
            }
            XCTAssertLessThan(Date().timeIntervalSince(started), 1, "must fail before security waits on an unlock dialog")
            try requireSecurity(["unlock-keychain", "-p", keychain.password, keychain.path])
            XCTAssertEqual(try printedValue(keychain).data, record.data + Data([10]))
        }
    }

    func testOversizedAndInvalidKeychainDocumentsAreRefusedWithoutTouchingTheItem() async throws {
        try await withTemporaryKeychain { keychain in
            let record = try read(keychain)
            let ref = try persistentRef(keychain)
            let oversizedKeychain = try credentialDocument(size: 131_073)
            let oversizedGlobal = try credentialDocument(size: 1_048_577)
            for invalid in [oversizedKeychain, oversizedGlobal, Data("not-json".utf8), Data("{}".utf8), Data(#"{"claudeAiOauth":{}}"#.utf8)] {
                XCTAssertThrowsError(try write(invalid, replacing: record, in: keychain)) {
                    XCTAssertEqual($0 as? MonitorError, .credentialWriteFailed)
                }
            }
            XCTAssertEqual(try persistentRef(keychain), ref)
            XCTAssertEqual(try printedValue(keychain).data, record.data + Data([10]))
        }
    }

    func testInvalidKeychainSelectorsAreRejectedBeforeAnyKeychainLookup() async throws {
        try await withTemporaryKeychain { keychain in
            let record = try read(keychain)
            let updated = try credentialDocument(size: 2_107, access: "fixture-new-access", refresh: "fixture-new-refresh")
            func rejected(account: String, service: String, path: String) {
                // A lookup that ran would report the missing item as .credentialChanged instead.
                XCTAssertThrowsError(try CredentialStore.updateExistingKeychain(updated, record: record, service: service,
                                                                                account: account, keychainPath: path)) {
                    XCTAssertEqual($0 as? MonitorError, .credentialWriteFailed)
                }
            }
            for account in ["", "user\" -s other", "user\n", "user\r", "user\u{2028}", "user\0", "$(command)", "`command`", "user\\escape"] {
                rejected(account: account, service: keychain.service, path: keychain.path)
            }
            for service in ["other-service", "Claude Code-credentials-123456789", "Claude Code-credentials\n",
                            "Claude Code-credentials\" -a other"] {
                rejected(account: keychain.account, service: service, path: keychain.path)
            }
            for path in ["", "relative.keychain-db", "/tmp/fixture\0other", "/tmp/fixture\nother",
                         "/tmp/fixture\rother", "/tmp/fixture\"other", "/tmp/fixture\\other", "/tmp/fixture\u{7f}other"] {
                rejected(account: keychain.account, service: keychain.service, path: path)
            }
            XCTAssertEqual(try printedValue(keychain).data, record.data + Data([10]))
        }
    }

    func testRefresherRenewsA2107ByteKeychainCredentialUsingTier2StdinPlain() async throws {
        try await withTemporaryKeychain { keychain in
            let initial = try read(keychain)
            guard case .stdinPlain = try CredentialStore.securityWritePlan(initial.data, account: keychain.account,
                                                                           service: keychain.service,
                                                                           keychainPath: keychain.path) else {
                return XCTFail("Expected Tier 2 .stdinPlain for 2,107B preflight write")
            }
            let ref = try persistentRef(keychain), access = try accessList(keychain)
            let outcome = try await refresh(through: keychain)
            XCTAssertEqual(outcome.credentials.accessToken, "fixture-new-access")
            XCTAssertEqual(outcome.credentials.refreshToken, "fixture-new-refresh")
            XCTAssertEqual(outcome.exchanges, 1)
            XCTAssertEqual(outcome.writes, 2, "preflight write and the renewal write")
            let saved = try read(keychain)
            guard case .stdinPlain = try CredentialStore.securityWritePlan(saved.data, account: keychain.account,
                                                                           service: keychain.service,
                                                                           keychainPath: keychain.path) else {
                return XCTFail("Expected Tier 2 .stdinPlain for 2,107B renewed document")
            }
            XCTAssertEqual(try saved.credentials.accessToken, "fixture-new-access")
            XCTAssertEqual(try persistentRef(keychain), ref)
            XCTAssertEqual(try accessList(keychain), access)
        }
    }

    func testRefresherSavesALargeUnicodeCredentialAsPlainAsciiJSONThatSecurityPrintsUnchanged() async throws {
        let note = "採樣🌿"
        let seed = try credentialDocument(size: 6_000, note: note)
        let seedRoot = try XCTUnwrap(JSONSerialization.jsonObject(with: seed) as? [String: Any])
        try await withTemporaryKeychain(seed: seed) { keychain in
            guard case .argvHex = try CredentialStore.securityWritePlan(seed, account: keychain.account,
                                                                        service: keychain.service,
                                                                        keychainPath: keychain.path) else {
                return XCTFail("Expected Tier 3 .argvHex for 6,000B Unicode credential")
            }
            // The premise: security prints a value holding non-ASCII bytes as hex, which Claude Code cannot parse.
            let before = try printedValue(keychain)
            XCTAssertEqual(before.status, 0)
            XCTAssertNotEqual(before.data.first, UInt8(ascii: "{"))
            let ref = try persistentRef(keychain), access = try accessList(keychain)

            let outcome = try await refresh(through: keychain)
            XCTAssertEqual(outcome.exchanges, 1)
            XCTAssertEqual(outcome.writes, 2, "preflight write and the renewal write")

            let printed = try printedValue(keychain)
            XCTAssertEqual(printed.status, 0)
            XCTAssertEqual(printed.data.last, 10)
            let json = Data(printed.data.dropLast())
            XCTAssertGreaterThan(json.count, 2_107)
            guard case .argvHex = try CredentialStore.securityWritePlan(json, account: keychain.account,
                                                                        service: keychain.service,
                                                                        keychainPath: keychain.path) else {
                return XCTFail("Expected Tier 3 .argvHex for 6,000B renewed credential")
            }
            XCTAssertTrue(json.allSatisfy { (0x20...0x7E).contains($0) }, "security printed hex or non-ASCII bytes")
            let escapedNote = ["63a1", "6a23", "d83c", "df3f"].map { #"\u"# + $0 }.joined()
            XCTAssertTrue(String(decoding: json, as: UTF8.self).contains(escapedNote))
            let root = try XCTUnwrap(JSONSerialization.jsonObject(with: json) as? [String: Any])
            let oauth = try XCTUnwrap(root["claudeAiOauth"] as? [String: Any])
            XCTAssertEqual(oauth["accessToken"] as? String, "fixture-new-access")
            XCTAssertEqual(oauth["refreshToken"] as? String, "fixture-new-refresh")
            XCTAssertEqual(root["mcpOAuth"] as? NSDictionary, seedRoot["mcpOAuth"] as? NSDictionary)
            let server = try XCTUnwrap((root["mcpOAuth"] as? [String: Any])?["fixture-server"] as? [String: Any])
            XCTAssertEqual(server["note"] as? String, note)
            XCTAssertEqual(try persistentRef(keychain), ref)
            XCTAssertEqual(try accessList(keychain), access)
        }
    }

    func testWholeKeychainDocumentAndHexArePreservedWithoutFallbackReads() throws {
        let profile = Profile(command: "claude-fixture", configDirectory: "/synthetic/nonexistent/claude")
        let plain = try CredentialStore.readStored(profile: profile, securityRead: { service in
            XCTAssertEqual(service, CredentialStore.serviceName(for: profile))
            return (original, 0)
        })
        XCTAssertEqual(plain.data, original)
        XCTAssertEqual(plain.source, .keychain(service: CredentialStore.serviceName(for: profile)))
        XCTAssertEqual(try plain.credentials.accessToken, "fixture-old-access")
        let hex = Data((original.map { String(format: "%02x", $0) }.joined() + "\n").utf8)
        let decoded = try CredentialStore.readStored(profile: profile, securityRead: { _ in (hex, 0) })
        XCTAssertEqual(decoded.data, original)
    }

    func testMalformedKeychainNeverFallsBackToExistingFile() throws {
        try fixture { profile, _ in
            for data in [Data("not-json".utf8), Data("7b0".utf8), Data("GG".utf8), Data("".utf8)] {
                XCTAssertThrowsError(try CredentialStore.readStored(profile: profile, securityRead: { _ in (data, 0) })) {
                    XCTAssertEqual($0 as? MonitorError, .noCredentials)
                }
            }
        }
    }

    func testSecurityTerminatorIsRemovedWithoutRemovingWhitespaceFromStoredValue() throws {
        XCTAssertEqual(try CredentialStore.decodeStoredJSON(original + Data([10])), original)
        let storedWithNewline = original + Data([10])
        XCTAssertEqual(try CredentialStore.decodeStoredJSON(storedWithNewline + Data([10])), storedWithNewline)
        let hex = Data((storedWithNewline.map { String(format: "%02x", $0) }.joined() + "\n").utf8)
        XCTAssertEqual(try CredentialStore.decodeStoredJSON(hex), storedWithNewline)
    }

    func testOnlyAbsentExactKeychainStatusAllowsFileFallback() throws {
        try fixture { profile, _ in
            for status: Int32 in [1, 36, 51, -25293] {
                XCTAssertThrowsError(try CredentialStore.readStored(profile: profile, securityRead: { _ in (Data(), status) })) {
                    XCTAssertEqual($0 as? MonitorError, .keychainLocked)
                }
            }
            XCTAssertEqual(try readFile(profile).data, original)
        }
    }

    func testUnresolvedOrNulPathFailsBeforeSecurityBoundary() {
        for path in ["", "relative/path", "/tmp/fixture\0other"] {
            XCTAssertThrowsError(try CredentialStore.readStored(profile: Profile(command: "claude-fixture", configDirectory: path), securityRead: { _ in
                XCTFail("Invalid profiles must not query Keychain"); return (Data(), 44)
            }))
        }
    }

    func testFileRenewalPreservesWholeDocumentAndUsesPrivateAtomicReplacement() throws {
        try fixture { profile, file in
            let record = try readFile(profile)
            let before = try info(file)
            try CredentialStore.writeStored(renewed, replacing: record)
            let after = try info(file)
            XCTAssertNotEqual(before.st_ino, after.st_ino)
            XCTAssertEqual(after.st_mode & 0o777, 0o600)
            XCTAssertEqual(after.st_uid, geteuid())
            XCTAssertEqual(after.st_nlink, 1)
            XCTAssertEqual(try Data(contentsOf: file), renewed)
            XCTAssertEqual(try readFile(profile).credentials.accessToken, "fixture-new-access")
            let fields = try XCTUnwrap(JSONSerialization.jsonObject(with: renewed) as? [String: Any])
            XCTAssertEqual(fields["unknownRoot"] as? [Int], [1, 2])
            XCTAssertEqual(try FileManager.default.contentsOfDirectory(atPath: file.deletingLastPathComponent().path), [".credentials.json"])
        }
    }

    func testPreflightDoesNotChangeContentsInodeOrPermissions() throws {
        try fixture { profile, file in
            let record = try readFile(profile), before = try info(file)
            try CredentialStore.writeStored(record.data, replacing: record)
            let after = try info(file)
            XCTAssertEqual(before.st_ino, after.st_ino)
            XCTAssertEqual(before.st_mode, after.st_mode)
            XCTAssertEqual(try Data(contentsOf: file), original)
            XCTAssertEqual(try FileManager.default.contentsOfDirectory(atPath: file.deletingLastPathComponent().path), [".credentials.json"])
        }
    }

    func testChangedRawContentsInSameInodeAreNeverOverwritten() throws {
        try fixture { profile, file in
            let record = try readFile(profile), before = try info(file)
            let changed = Data((String(decoding: original, as: UTF8.self) + "\n").utf8)
            try changed.write(to: file)
            XCTAssertEqual(try info(file).st_ino, before.st_ino)
            XCTAssertThrowsError(try CredentialStore.writeStored(renewed, replacing: record)) {
                XCTAssertEqual($0 as? MonitorError, .credentialChanged)
            }
            XCTAssertEqual(try Data(contentsOf: file), changed)
        }
    }

    func testSameContentsInReplacementInodeAreNeverOverwritten() throws {
        try fixture { profile, file in
            let record = try readFile(profile)
            try FileManager.default.moveItem(at: file, to: file.appendingPathExtension("old"))
            try original.write(to: file)
            XCTAssertThrowsError(try CredentialStore.writeStored(renewed, replacing: record)) {
                XCTAssertEqual($0 as? MonitorError, .credentialChanged)
            }
            XCTAssertEqual(try Data(contentsOf: file), original)
        }
    }

    func testDeletedCredentialFileIsNotRecreated() throws {
        try fixture { profile, file in
            let record = try readFile(profile)
            try FileManager.default.removeItem(at: file)
            XCTAssertThrowsError(try CredentialStore.writeStored(renewed, replacing: record)) {
                XCTAssertEqual($0 as? MonitorError, .credentialChanged)
            }
            XCTAssertFalse(FileManager.default.fileExists(atPath: file.path))
            XCTAssertTrue(try FileManager.default.contentsOfDirectory(atPath: file.deletingLastPathComponent().path).isEmpty)
        }
    }

    func testSymlinkCredentialFileIsNeitherReadNorReplaced() throws {
        try fixture { profile, file in
            let record = try readFile(profile), target = file.appendingPathExtension("actual")
            try FileManager.default.moveItem(at: file, to: target)
            try FileManager.default.createSymbolicLink(at: file, withDestinationURL: target)
            XCTAssertThrowsError(try readFile(profile))
            XCTAssertThrowsError(try CredentialStore.writeStored(renewed, replacing: record))
            XCTAssertEqual(try Data(contentsOf: target), original)
            XCTAssertEqual(try info(file).st_mode & mode_t(S_IFMT), mode_t(S_IFLNK))
        }
    }

    func testHardLinkedCredentialFileIsNeitherReadNorReplaced() throws {
        try fixture { profile, file in
            let record = try readFile(profile), alias = file.appendingPathExtension("alias")
            XCTAssertEqual(link(file.path, alias.path), 0)
            XCTAssertThrowsError(try readFile(profile))
            XCTAssertThrowsError(try CredentialStore.writeStored(renewed, replacing: record))
            XCTAssertEqual(try Data(contentsOf: file), original)
            XCTAssertEqual(try Data(contentsOf: alias), original)
        }
    }

    func testReplacedParentDirectoryDoesNotRedirectCredentialWrite() throws {
        try fixture { profile, file in
            let record = try readFile(profile), directory = file.deletingLastPathComponent()
            let moved = directory.appendingPathExtension("old")
            try FileManager.default.moveItem(at: directory, to: moved)
            defer { try? FileManager.default.removeItem(at: moved) }
            try FileManager.default.createDirectory(at: directory, withIntermediateDirectories: false, attributes: [.posixPermissions: 0o700])
            try original.write(to: file)
            XCTAssertThrowsError(try CredentialStore.writeStored(renewed, replacing: record))
            XCTAssertEqual(try Data(contentsOf: file), original)
            XCTAssertEqual(try Data(contentsOf: moved.appendingPathComponent(".credentials.json")), original)
        }
    }

    func testSharedWritableParentIsRefused() throws {
        try fixture { profile, file in
            let record = try readFile(profile), directory = file.deletingLastPathComponent()
            XCTAssertEqual(chmod(directory.path, 0o770), 0)
            defer { chmod(directory.path, 0o700) }
            XCTAssertThrowsError(try readFile(profile))
            XCTAssertThrowsError(try CredentialStore.writeStored(renewed, replacing: record))
            XCTAssertEqual(try Data(contentsOf: file), original)
        }
    }

    func testMalformedOrOversizedReplacementCannotTouchExistingCredentials() throws {
        try fixture { profile, file in
            let record = try readFile(profile)
            for invalid in [Data("{}".utf8), Data(repeating: 32, count: 1_048_577)] {
                XCTAssertThrowsError(try CredentialStore.writeStored(invalid, replacing: record)) {
                    XCTAssertEqual($0 as? MonitorError, .credentialWriteFailed)
                }
            }
            XCTAssertEqual(try Data(contentsOf: file), original)
        }
    }

    func testFileBackendStillSupportsOneMiBCredentialDocument() throws {
        try fixture { profile, file in
            let record = try readFile(profile)
            let oneMiB = try credentialDocument(size: 1_048_576, access: "fixture-1mib-access", refresh: "fixture-1mib-refresh")
            try CredentialStore.writeStored(oneMiB, replacing: record)
            XCTAssertEqual(try Data(contentsOf: file), oneMiB)
            XCTAssertEqual(try readFile(profile).credentials.accessToken, "fixture-1mib-access")
        }
    }

    func testMismatchedSourceBindingFailsBeforeAnyKeychainWrite() throws {
        try fixture { profile, file in
            let record = StoredCredentials(profile: profile, data: original, source: .keychain(service: "not-the-profile-service"))
            XCTAssertThrowsError(try CredentialStore.writeStored(renewed, replacing: record)) {
                XCTAssertEqual($0 as? MonitorError, .credentialChanged)
            }
            XCTAssertEqual(try Data(contentsOf: file), original)
        }
    }
}
