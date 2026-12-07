import ClaudockCore
import CryptoKit
import Foundation
import XCTest

final class ClaudockCoreTests: XCTestCase {
    private func withTempHome(_ body: (URL) throws -> Void) throws {
        let root = FileManager.default.temporaryDirectory
            .appendingPathComponent("claudock-ffi-swift-\(UUID().uuidString)", isDirectory: true)
        try FileManager.default.createDirectory(at: root, withIntermediateDirectories: true)
        defer { try? FileManager.default.removeItem(at: root) }
        try body(root)
    }

    func testABIVersionAndServiceNameParity() throws {
        XCTAssertEqual(ClaudockKernel.abiVersion(), 1)
        XCTAssertEqual(
            try ClaudockKernel.serviceName(command: "claude", configDirectory: "/Users/test/.claude"),
            "Claude Code-credentials"
        )

        // NFD vs NFC paths must yield identical Swift SHA-256 service names.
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

            let now = Date(timeIntervalSince1970: 1_800_000_000) // 2027-01-15T08:00:00.000Z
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
            // Future reading (> now + 60s) with no cooldown is filtered out.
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
}
