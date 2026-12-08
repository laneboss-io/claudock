import ClaudockCore
import XCTest
@testable import ClaudeUsage

final class MonitorStoreTests: XCTestCase {
    func testAnalyticsLoadsOnlyOnDemandAndRefreshesWhenRequested() async {
        await MainActor.run {
            let store = MonitorStore(isDemo: true)
            store.refresh()
            XCTAssertFalse(store.accounts.isEmpty)
            XCTAssertNil(store.analytics, "The accounts widget should not scan or build analytics at startup")
            store.loadAnalytics(force: false)
            XCTAssertNotNil(store.analytics)
            store.analyticsDays = 30
            XCTAssertNotNil(store.analytics)
        }
    }

    func testVertexBudgetIsVisibleAndFilterable() throws {
        let vertex = try VertexConfiguration(project: "example-project", region: "global")
        let profile = Profile(command: "claude-cloud", configDirectory: "/tmp/cloud", managed: true, authKind: .vertex, vertex: vertex)
        let account = AccountState(profile: profile, credit: APICreditStatus(balance: 100, spent: 25, asOf: Date()))
        XCTAssertEqual(account.percentLeft(at: Date()), 75)
        XCTAssertEqual(account.consoleLabel, "Vertex AI · example-project · global")
        XCTAssertTrue(AccountKindFilter.vertex.includes(profile))
        XCTAssertFalse(AccountKindFilter.subscription.includes(profile))
    }

    func testSignInFailureSubscriptionNeedsAttentionAndCountsTowardAttentionCount() async {
        let now = Date(timeIntervalSince1970: 1_800_000_000)
        let profile = Profile(command: "claude-synth-auth", configDirectory: "/tmp/synth-auth", managed: true)
        let staleHighSnapshot = UsageSnapshot(
            windows: [
                UsageWindow(id: "five_hour", title: "5-hour session", percent: 95, resetsAt: now.addingTimeInterval(3600)),
            ],
            fetchedAt: now.addingTimeInterval(-7200)
        )

        for err in [MonitorError.loginRequired, .noCredentials, .expired, .unauthorized, .refreshUncertain, .permissionDenied] {
            let stale = AccountState(profile: profile, snapshot: staleHighSnapshot, error: err)
            XCTAssertEqual(stale.availability(at: now), .attention)

            let broken = AccountState(profile: profile, error: err)
            XCTAssertEqual(broken.availability(at: now), .attention)
        }

        await MainActor.run {
            let store = MonitorStore(isDemo: true)
            store.now = now
            store.accounts = [
                AccountState(profile: profile, snapshot: staleHighSnapshot, error: .loginRequired),
                AccountState(
                    profile: Profile(command: "claude-synth-nocred", configDirectory: "/tmp/synth-nocred", managed: true),
                    error: .noCredentials
                ),
            ]
            XCTAssertEqual(store.attentionCount, 2)
            XCTAssertEqual(store.availabilityCounts[.attention], 2)

            store.accounts.append(
                AccountState(
                    profile: Profile(command: "claude-synth-net", configDirectory: "/tmp/synth-net", managed: true),
                    error: .network
                )
            )
            XCTAssertEqual(store.attentionCount, 3)
        }
    }

    func testLiveSubscriptionClassifiesByHeadroom() async {
        let now = Date(timeIntervalSince1970: 1_800_000_000)
        let profile = Profile(command: "claude-synth-live", configDirectory: "/tmp/synth-live", managed: true)

        func snapshot(percent: Double) -> UsageSnapshot {
            UsageSnapshot(
                windows: [
                    UsageWindow(id: "five_hour", title: "5-hour session", percent: percent, resetsAt: now.addingTimeInterval(3600)),
                ],
                fetchedAt: now
            )
        }

        let avail = AccountState(profile: profile, snapshot: snapshot(percent: 40), error: nil)
        XCTAssertEqual(avail.availability(at: now), .available)

        let near = AccountState(profile: profile, snapshot: snapshot(percent: 93), error: nil)
        XCTAssertEqual(near.availability(at: now), .nearLimit)

        let full = AccountState(profile: profile, snapshot: snapshot(percent: 100), error: nil)
        XCTAssertEqual(full.availability(at: now), .full)

        await MainActor.run {
            let store = MonitorStore(isDemo: true)
            store.now = now
            store.accounts = [avail, near]
            XCTAssertEqual(store.attentionCount, 1, "Live peak >= 90 increments attentionCount")
        }
    }
}
