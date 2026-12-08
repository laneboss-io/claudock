import ClaudockCoreFFI
import Foundation

public struct KernelError: Error, LocalizedError, Equatable, Decodable, Sendable {
    public let code: String
    public let message: String
    public let retryAt: Date?
    public let statusCode: Int?

    public init(code: String, message: String, retryAt: Date? = nil, statusCode: Int? = nil) {
        self.code = code
        self.message = message
        self.retryAt = retryAt
        self.statusCode = statusCode
    }

    public var errorDescription: String? { message }
}

private struct Envelope<T: Decodable>: Decodable {
    let ok: T?
    let err: KernelError?
}

public struct KernelEndpoint: Codable, Equatable, Sendable {
    public let baseURL: String
    public let model: String
    public let behavesAs: String?

    public init(baseURL: String, model: String, behavesAs: String? = nil) {
        self.baseURL = baseURL
        self.model = model
        self.behavesAs = behavesAs
    }
}

public struct KernelVertex: Codable, Equatable, Sendable {
    public let project: String
    public let region: String
    public let adc: String?

    public init(project: String, region: String, adc: String? = nil) {
        self.project = project
        self.region = region
        self.adc = adc
    }
}

public struct KernelProfile: Codable, Equatable, Sendable {
    public let command: String
    public let configDirectory: String
    public let isVertex: Bool
    public let discoveryNote: String?
    public let registryID: String?
    public let managed: Bool
    public let authKind: String?
    public let endpoint: KernelEndpoint?
    public let vertex: KernelVertex?

    public init(
        command: String,
        configDirectory: String,
        isVertex: Bool = false,
        discoveryNote: String? = nil,
        registryID: String? = nil,
        managed: Bool = false,
        authKind: String? = nil,
        endpoint: KernelEndpoint? = nil,
        vertex: KernelVertex? = nil
    ) {
        self.command = command
        self.configDirectory = configDirectory
        self.isVertex = isVertex
        self.discoveryNote = discoveryNote
        self.registryID = registryID
        self.managed = managed
        self.authKind = authKind
        self.endpoint = endpoint
        self.vertex = vertex
    }
}

public struct KernelUsageWindow: Codable, Equatable, Sendable {
    public let id: String
    public let title: String
    public let percent: Double
    public let resetsAt: Date?
}

public struct KernelUsageReading: Codable, Equatable, Sendable {
    public let plan: String
    public let fetchedAt: Date
    public let windows: [KernelUsageWindow]
    public let extraUsageEnabled: Bool
    public let extraUsagePercent: Double?
}

public struct KernelUsageCacheEntry: Codable, Equatable, Sendable {
    public let reading: KernelUsageReading?
    public let retryAt: Date?
    public let rateLimits: Int?
}

public struct KernelUsageCache: Codable, Equatable, Sendable {
    public let version: Int
    public let profiles: [String: KernelUsageCacheEntry]
}

public struct KernelFetchRequest: Encodable, Sendable {
    public let home: String
    public let command: String?
    public let configDirectory: String?
    public let renew: Bool
    public let maxAgeSecs: UInt64?
    public let lockWaitSecs: UInt64?

    public init(
        home: String,
        command: String? = nil,
        configDirectory: String? = nil,
        renew: Bool = false,
        maxAgeSecs: UInt64? = nil,
        lockWaitSecs: UInt64? = nil
    ) {
        self.home = home
        self.command = command
        self.configDirectory = configDirectory
        self.renew = renew
        self.maxAgeSecs = maxAgeSecs
        self.lockWaitSecs = lockWaitSecs
    }
}

public struct KernelFetchRowResult: Decodable, Equatable, Sendable {
    public let kind: String
    public let reading: KernelUsageReading?
    public let error: KernelError?
}

public struct KernelFetchRow: Decodable, Equatable, Sendable {
    public let id: String
    public let name: String
    public let command: String
    public let serviceName: String
    public let result: KernelFetchRowResult
}

public struct KernelFetchPassResult: Decodable, Equatable, Sendable {
    public let profiles: [KernelFetchRow]
}

public struct KernelAccountReading: Decodable, Equatable, Sendable {
    public let email: String?
    public let plan: String?
    public let usage: KernelFetchRowResult?
    public let error: KernelError?
    public let credit: KernelCreditStatus?
    public let creditError: String?
    public let organization: String?
    public let hasInferenceToken: Bool

    private enum CodingKeys: String, CodingKey {
        case email, plan, usage, error, credit, creditError, organization, hasInferenceToken
    }

    public init(from decoder: Decoder) throws {
        let container = try decoder.container(keyedBy: CodingKeys.self)
        self.email = try container.decodeIfPresent(String.self, forKey: .email)
        self.plan = try container.decodeIfPresent(String.self, forKey: .plan)
        self.usage = try container.decodeIfPresent(KernelFetchRowResult.self, forKey: .usage)
        self.error = try container.decodeIfPresent(KernelError.self, forKey: .error)
        self.credit = try container.decodeIfPresent(KernelCreditStatus.self, forKey: .credit)
        self.creditError = try container.decodeIfPresent(String.self, forKey: .creditError)
        self.organization = try container.decodeIfPresent(String.self, forKey: .organization)
        self.hasInferenceToken = try container.decodeIfPresent(Bool.self, forKey: .hasInferenceToken) ?? false
    }
}

public struct KernelCredentialDetails: Decodable, Equatable, Sendable {
    public let email: String?
    public let plan: String?
}

public struct KernelKeyStatus: Decodable, Equatable, Sendable {
    public let saved: Bool
    public let service: String
}

public struct KernelConsoleLoginStatus: Decodable, Equatable, Sendable {
    public let signedIn: Bool
    public let organizationName: String?
    public let service: String
}

public struct KernelMintTokenStatus: Decodable, Equatable, Sendable {
    public let status: String
    public let expiresAt: Date?
    public let identityVerified: Bool
}

public struct KernelMintTokenDeleteResult: Decodable, Equatable, Sendable {
    public let deleted: Bool
    public let service: String
}

public struct KernelMintTokenFlowStart: Decodable, Equatable, Sendable {
    public let flowId: String
    public let authorizationURL: String
}

public struct KernelMintTokenFlowResult: Decodable, Equatable, Sendable {
    public let expiresAt: Date?
    public let provenance: String
    public let identityVerified: Bool
}

public struct KernelKeychainItem: Decodable, Equatable, Sendable {
    public let kind: String
    public let service: String
    public let title: String
    public let deleteCommand: String
}

public struct KernelKeychainLookup: Decodable, Equatable, Sendable {
    public let existing: [KernelKeychainItem]
    public let unchecked: [KernelKeychainItem]
}

public struct KernelCreditStatus: Decodable, Equatable, Sendable {
    public let balance: String
    public let spent: String
    public let left: String
    public let usedPercent: String
    public let fraction: Double
    public let isLow: Bool
    public let leftText: String
    public let balanceText: String
    public let usageWindow: String
    public let asOf: Date
}

public struct KernelAnalyticsResult: Decodable, Equatable, Sendable {
    public let snapshot: AnalyticsSnapshot
    public let lastReadBytes: Int64
}

public struct KernelSharedWorkspaceSyncReport: Codable, Equatable, Sendable {
    public let dryRun: Bool
    public let profilesScanned: Int
    public let linksCreated: Int
    public let entriesMerged: Int
    public let backupsCreated: Int
    public let claudeJsonUpdated: Int
    public let mcpOAuthUpdated: Int
    public let backupDirectory: String?
    public let mcpOAuthServers: [String]
    public let warnings: [String]
}

private struct CreditStatusBox: Decodable {
    let status: KernelCreditStatus?
}

private struct ExecutablePathBox: Decodable {
    let path: String?
}

private struct FetcherIDBox: Decodable {
    let fetcherId: String
}

public enum ClaudockKernel {
    public static func abiVersion() -> UInt32 {
        claudock_abi_version()
    }

    public static func serviceName(command: String, configDirectory: String) throws -> String {
        let ptr = command.withCString { cmdPtr in
            configDirectory.withCString { dirPtr in
                claudock_service_name_json(cmdPtr, dirPtr)
            }
        }
        return try decodeEnvelope(ptr)
    }

    public static func listProfiles(home: String) throws -> [KernelProfile] {
        let ptr = home.withCString { claudock_list_profiles_json($0) }
        return try decodeEnvelope(ptr)
    }

    public static func readUsageCache(home: String, now: Date = Date()) throws -> KernelUsageCache {
        let ms = Int64((now.timeIntervalSince1970 * 1000.0).rounded())
        let ptr = home.withCString { claudock_read_usage_cache_json($0, ms) }
        return try decodeEnvelope(ptr)
    }

    public static func fetchUsagePass(_ request: KernelFetchRequest) throws -> KernelFetchPassResult {
        try callJSON(request, claudock_fetch_usage_pass_json)
    }

    public static func usageFetcherStart(home: String, lockWaitSecs: UInt64 = 2) throws -> String {
        struct Req: Encodable {
            let home: String
            let lockWaitSecs: UInt64
        }
        let box: FetcherIDBox = try callJSON(
            Req(home: home, lockWaitSecs: lockWaitSecs),
            claudock_usage_fetcher_start_json
        )
        return box.fetcherId
    }

    public static func usageFetcherFinish(fetcherID: String) throws {
        let ptr = fetcherID.withCString { claudock_usage_fetcher_finish_json($0) }
        let _: Bool = try decodeEnvelope(ptr)
    }

    public static func readAccount(
        profile: KernelProfile,
        home: String,
        fetcherID: String? = nil,
        renew: Bool = true,
        maxAgeSecs: UInt64 = 0,
        lockWaitSecs: UInt64 = 2
    ) throws -> KernelAccountReading {
        struct Req: Encodable {
            let home: String
            let profile: KernelProfile
            let fetcherId: String?
            let renew: Bool
            let maxAgeSecs: UInt64
            let lockWaitSecs: UInt64
        }
        return try callJSON(
            Req(
                home: home,
                profile: profile,
                fetcherId: fetcherID,
                renew: renew,
                maxAgeSecs: maxAgeSecs,
                lockWaitSecs: lockWaitSecs
            ),
            claudock_read_account_json
        )
    }

    public static func credentialDetails(
        profile: KernelProfile,
        home: String,
        includePlan: Bool = true
    ) throws -> KernelCredentialDetails {
        struct Req: Encodable {
            let home: String
            let profile: KernelProfile
            let includePlan: Bool
        }
        return try callJSON(
            Req(home: home, profile: profile, includePlan: includePlan),
            claudock_credential_details_json
        )
    }

    // MARK: Session Analytics

    public static func analyticsDefaultCachePath(home: String) throws -> String {
        let ptr = home.withCString { claudock_analytics_default_cache_path_json($0) }
        return try decodeEnvelope(ptr)
    }

    public static func analyticsCacheRelease(cacheID: String) throws {
        let ptr = cacheID.withCString { claudock_analytics_cache_release_json($0) }
        let _: Bool = try decodeEnvelope(ptr)
    }

    public static func scanAnalytics(
        home: String,
        profiles: [KernelProfile],
        since: Date,
        now: Date = Date(),
        cacheID: String? = nil,
        cachePath: String? = nil,
        useCache: Bool? = nil,
        writeIntervalSecs: UInt64 = 0,
        tzOffsetSecs: Int32? = nil
    ) throws -> KernelAnalyticsResult {
        struct Req: Encodable {
            let home: String
            let profiles: [KernelProfile]
            let sinceUnixMs: Int64
            let nowUnixMs: Int64
            let cacheId: String?
            let cachePath: String?
            let useCache: Bool?
            let writeIntervalSecs: UInt64
            let tzOffsetSecs: Int32?
        }
        let sinceMs = Int64((since.timeIntervalSince1970 * 1000.0).rounded())
        let nowMs = Int64((now.timeIntervalSince1970 * 1000.0).rounded())
        return try callJSON(
            Req(
                home: home,
                profiles: profiles,
                sinceUnixMs: sinceMs,
                nowUnixMs: nowMs,
                cacheId: cacheID,
                cachePath: cachePath,
                useCache: useCache,
                writeIntervalSecs: writeIntervalSecs,
                tzOffsetSecs: tzOffsetSecs
            ),
            claudock_scan_analytics_json
        )
    }

    // MARK: Profile Mutations

    public static func addProfile(
        name: String,
        configDirectory: String? = nil,
        home: String
    ) throws -> KernelProfile {
        struct Req: Encodable {
            let home: String
            let name: String
            let configDirectory: String?
        }
        return try callJSON(
            Req(home: home, name: name, configDirectory: configDirectory),
            claudock_profile_add_json
        )
    }

    public static func addAPIKeyProfile(
        name: String,
        apiKey: String,
        configDirectory: String? = nil,
        home: String
    ) throws -> KernelProfile {
        struct Req: Encodable {
            let home: String
            let name: String
            let apiKey: String
            let configDirectory: String?
        }
        return try callJSON(
            Req(home: home, name: name, apiKey: apiKey, configDirectory: configDirectory),
            claudock_profile_add_api_key_json
        )
    }

    public static func addConsoleLoginProfile(
        name: String,
        configDirectory: String? = nil,
        home: String
    ) throws -> KernelProfile {
        struct Req: Encodable {
            let home: String
            let name: String
            let configDirectory: String?
        }
        return try callJSON(
            Req(home: home, name: name, configDirectory: configDirectory),
            claudock_profile_add_console_login_json
        )
    }

    public static func addEndpointProfile(
        name: String,
        baseURL: String,
        model: String,
        behavesAs: String? = nil,
        apiKey: String,
        home: String
    ) throws -> KernelProfile {
        struct Req: Encodable {
            let home: String
            let name: String
            let baseURL: String
            let model: String
            let behavesAs: String?
            let apiKey: String
        }
        return try callJSON(
            Req(
                home: home,
                name: name,
                baseURL: baseURL,
                model: model,
                behavesAs: behavesAs,
                apiKey: apiKey
            ),
            claudock_profile_add_endpoint_json
        )
    }

    public static func addVertexProfile(
        name: String,
        project: String,
        region: String,
        adc: String? = nil,
        configDirectory: String? = nil,
        home: String
    ) throws -> KernelProfile {
        struct Req: Encodable {
            let home: String
            let name: String
            let project: String
            let region: String
            let adc: String?
            let configDirectory: String?
        }
        return try callJSON(
            Req(
                home: home,
                name: name,
                project: project,
                region: region,
                adc: adc,
                configDirectory: configDirectory
            ),
            claudock_profile_add_vertex_json
        )
    }

    public static func addCodexProfile(
        name: String,
        configDirectory: String? = nil,
        home: String
    ) throws -> KernelProfile {
        struct Req: Encodable {
            let home: String
            let name: String
            let configDirectory: String?
        }
        return try callJSON(
            Req(home: home, name: name, configDirectory: configDirectory),
            claudock_profile_add_codex_json
        )
    }

    public static func renameProfile(
        _ profile: KernelProfile,
        to newName: String,
        home: String
    ) throws -> KernelProfile {
        struct Req: Encodable {
            let home: String
            let profile: KernelProfile
            let newName: String
        }
        return try callJSON(
            Req(home: home, profile: profile, newName: newName),
            claudock_profile_rename_json
        )
    }

    public static func removeProfile(_ profile: KernelProfile, home: String) throws {
        struct Req: Encodable {
            let home: String
            let profile: KernelProfile
        }
        let _: Bool = try callJSON(Req(home: home, profile: profile), claudock_profile_remove_json)
    }

    public static func setEndpoint(
        _ endpoint: KernelEndpoint,
        for profile: KernelProfile,
        home: String
    ) throws -> KernelProfile {
        struct Req: Encodable {
            let home: String
            let profile: KernelProfile
            let baseURL: String
            let model: String
            let behavesAs: String?
        }
        return try callJSON(
            Req(
                home: home,
                profile: profile,
                baseURL: endpoint.baseURL,
                model: endpoint.model,
                behavesAs: endpoint.behavesAs
            ),
            claudock_profile_set_endpoint_json
        )
    }

    public static func setAuthKind(
        _ authKind: String,
        for profile: KernelProfile,
        apiKey: String? = nil,
        home: String
    ) throws -> KernelProfile {
        struct Req: Encodable {
            let home: String
            let profile: KernelProfile
            let authKind: String
            let apiKey: String?
        }
        return try callJSON(
            Req(home: home, profile: profile, authKind: authKind, apiKey: apiKey),
            claudock_profile_set_auth_kind_json
        )
    }

    public static func importShellProfiles(home: String) throws -> [KernelProfile] {
        let ptr = home.withCString { claudock_profile_import_shell_json($0) }
        return try decodeEnvelope(ptr)
    }

    public static func syncSharedProfiles(
        home: String,
        dryRun: Bool = false,
        syncMcpOAuth: Bool = true
    ) throws -> KernelSharedWorkspaceSyncReport {
        struct Req: Encodable {
            let home: String
            let dryRun: Bool
            let syncMcpOAuth: Bool
        }
        return try callJSON(
            Req(home: home, dryRun: dryRun, syncMcpOAuth: syncMcpOAuth),
            claudock_sync_shared_profiles_json
        )
    }

    // MARK: Secrets & Keychain Inventory

    public static func apiKeyStatus(profile: KernelProfile, home: String) throws -> KernelKeyStatus {
        struct Req: Encodable { let home: String; let profile: KernelProfile }
        return try callJSON(Req(home: home, profile: profile), claudock_api_key_status_json)
    }

    public static func saveAPIKey(_ apiKey: String, profile: KernelProfile, home: String) throws {
        struct Req: Encodable { let home: String; let profile: KernelProfile; let apiKey: String }
        let _: Bool = try callJSON(
            Req(home: home, profile: profile, apiKey: apiKey),
            claudock_api_key_save_json
        )
    }

    public static func deleteAPIKey(profile: KernelProfile, home: String) throws {
        struct Req: Encodable { let home: String; let profile: KernelProfile }
        let _: Bool = try callJSON(Req(home: home, profile: profile), claudock_api_key_delete_json)
    }

    public static func endpointKeyStatus(
        profile: KernelProfile,
        home: String
    ) throws -> KernelKeyStatus {
        struct Req: Encodable { let home: String; let profile: KernelProfile }
        return try callJSON(Req(home: home, profile: profile), claudock_endpoint_key_status_json)
    }

    public static func saveEndpointKey(
        _ apiKey: String,
        profile: KernelProfile,
        home: String
    ) throws {
        struct Req: Encodable { let home: String; let profile: KernelProfile; let apiKey: String }
        let _: Bool = try callJSON(
            Req(home: home, profile: profile, apiKey: apiKey),
            claudock_endpoint_key_save_json
        )
    }

    public static func deleteEndpointKey(profile: KernelProfile, home: String) throws {
        struct Req: Encodable { let home: String; let profile: KernelProfile }
        let _: Bool = try callJSON(
            Req(home: home, profile: profile),
            claudock_endpoint_key_delete_json
        )
    }

    public static func consoleLoginStatus(
        profile: KernelProfile,
        home: String
    ) throws -> KernelConsoleLoginStatus {
        struct Req: Encodable { let home: String; let profile: KernelProfile }
        return try callJSON(Req(home: home, profile: profile), claudock_console_login_status_json)
    }

    public static func mintTokenStatus(
        profile: KernelProfile,
        home: String,
        now: Date = Date()
    ) throws -> KernelMintTokenStatus {
        struct Req: Encodable {
            let home: String
            let profile: KernelProfile
            let nowUnixMs: Int64
        }
        let ms = Int64((now.timeIntervalSince1970 * 1000.0).rounded())
        return try callJSON(
            Req(home: home, profile: profile, nowUnixMs: ms),
            claudock_mint_token_status_json
        )
    }

    public static func importMintToken(
        _ token: String,
        profile: KernelProfile,
        expiresAt: Date? = nil,
        home: String
    ) throws -> KernelMintTokenStatus {
        struct Req: Encodable {
            let home: String
            let profile: KernelProfile
            let token: String
            let expiresAt: String?
        }
        let expText = expiresAt.map { ISO8601DateFormatter().string(from: $0) }
        return try callJSON(
            Req(home: home, profile: profile, token: token, expiresAt: expText),
            claudock_mint_token_import_json
        )
    }

    public static func deleteMintToken(
        profile: KernelProfile,
        home: String
    ) throws -> KernelMintTokenDeleteResult {
        struct Req: Encodable { let home: String; let profile: KernelProfile }
        return try callJSON(Req(home: home, profile: profile), claudock_mint_token_delete_json)
    }

    public static func mintTokenFlowStart(
        profile: KernelProfile,
        home: String
    ) throws -> KernelMintTokenFlowStart {
        struct Req: Encodable { let home: String; let profile: KernelProfile }
        return try callJSON(Req(home: home, profile: profile), claudock_mint_token_flow_start_json)
    }

    public static func mintTokenFlowFinish(
        flowID: String,
        pastedCode: String,
        home: String
    ) throws -> KernelMintTokenFlowResult {
        struct Req: Encodable {
            let home: String
            let flowId: String
            let pastedCode: String
        }
        return try callJSON(
            Req(home: home, flowId: flowID, pastedCode: pastedCode),
            claudock_mint_token_flow_finish_json
        )
    }

    public static func lookupProfileKeychainItems(
        profile: KernelProfile,
        home: String
    ) throws -> KernelKeychainLookup {
        struct Req: Encodable { let home: String; let profile: KernelProfile }
        return try callJSON(
            Req(home: home, profile: profile),
            claudock_profile_keychain_lookup_json
        )
    }

    // MARK: Credit Ledger

    public static func getCreditStatus(
        profile: KernelProfile,
        home: String
    ) throws -> KernelCreditStatus? {
        struct Req: Encodable { let home: String; let profile: KernelProfile }
        let box: CreditStatusBox = try callJSON(
            Req(home: home, profile: profile),
            claudock_credit_status_json
        )
        return box.status
    }

    public static func setCreditBalance(
        _ amount: String,
        profile: KernelProfile,
        home: String,
        now: Date = Date()
    ) throws -> KernelCreditStatus {
        struct Req: Encodable {
            let home: String
            let profile: KernelProfile
            let amount: String
            let nowUnixMs: Int64
        }
        let ms = Int64((now.timeIntervalSince1970 * 1000.0).rounded())
        return try callJSON(
            Req(home: home, profile: profile, amount: amount, nowUnixMs: ms),
            claudock_credit_set_balance_json
        )
    }

    // MARK: Shell Integration

    public static func shellStatus(home: String) throws -> Bool {
        let ptr = home.withCString { claudock_shell_status_json($0) }
        return try decodeEnvelope(ptr)
    }

    public static func shellEnable(cliPath: String, home: String) throws {
        struct Req: Encodable { let home: String; let cliPath: String }
        let _: Bool = try callJSON(Req(home: home, cliPath: cliPath), claudock_shell_enable_json)
    }

    public static func shellDisable(home: String) throws {
        let ptr = home.withCString { claudock_shell_disable_json($0) }
        let _: Bool = try decodeEnvelope(ptr)
    }

    public static func shellUpgradeIfEnabled(home: String) throws -> Bool {
        let ptr = home.withCString { claudock_shell_upgrade_if_enabled_json($0) }
        return try decodeEnvelope(ptr)
    }

    // MARK: Token Policy

    public static func isInferenceTokenRequired(home: String) throws -> Bool {
        let ptr = home.withCString { claudock_require_token_status_json($0) }
        return try decodeEnvelope(ptr)
    }

    public static func setInferenceTokenRequired(_ required: Bool, home: String) throws {
        struct Req: Encodable { let home: String; let required: Bool }
        let _: Bool = try callJSON(
            Req(home: home, required: required),
            claudock_require_token_set_json
        )
    }

    // MARK: Launch & Executable Resolution

    public static func findClaudeExecutable(
        home: String,
        pathEnv: String? = ProcessInfo.processInfo.environment["PATH"],
        customPath: String? = nil
    ) throws -> String? {
        struct Req: Encodable {
            let home: String
            let pathEnv: String?
            let customPath: String?
        }
        let box: ExecutablePathBox = try callJSON(
            Req(home: home, pathEnv: pathEnv, customPath: customPath),
            claudock_claude_executable_json
        )
        return box.path
    }

    public static func launchScript(
        profile: KernelProfile,
        executable: String,
        arguments: [String],
        workingDirectory: String
    ) throws -> String {
        struct Req: Encodable {
            let profile: KernelProfile
            let executable: String
            let arguments: [String]
            let workingDirectory: String
        }
        return try callJSON(
            Req(
                profile: profile,
                executable: executable,
                arguments: arguments,
                workingDirectory: workingDirectory
            ),
            claudock_launch_script_json
        )
    }

    // MARK: Helpers

    private static func callJSON<Req: Encodable, Res: Decodable>(
        _ request: Req,
        _ fn: (UnsafePointer<CChar>?) -> UnsafeMutablePointer<CChar>?
    ) throws -> Res {
        let encoded = try JSONEncoder().encode(request)
        guard let requestJSON = String(data: encoded, encoding: .utf8) else {
            throw KernelError(code: "invalid_json", message: "could not encode request")
        }
        let ptr = requestJSON.withCString { fn($0) }
        return try decodeEnvelope(ptr)
    }

    private static func decodeEnvelope<T: Decodable>(_ ptr: UnsafeMutablePointer<CChar>?) throws -> T {
        guard let ptr else {
            throw KernelError(code: "null_response", message: "FFI returned NULL")
        }
        defer { claudock_string_free(ptr) }
        let jsonText = String(cString: ptr)
        let data = Data(jsonText.utf8)
        let envelope = try makeDecoder().decode(Envelope<T>.self, from: data)
        if let err = envelope.err {
            throw err
        }
        guard let ok = envelope.ok else {
            throw KernelError(code: "invalid_envelope", message: "FFI envelope missing both ok and err")
        }
        return ok
    }

    private static func makeDecoder() -> JSONDecoder {
        let decoder = JSONDecoder()
        decoder.dateDecodingStrategy = .custom { decoder in
            let container = try decoder.singleValueContainer()
            let text = try container.decode(String.self)
            let withFractional = ISO8601DateFormatter()
            withFractional.formatOptions = [.withInternetDateTime, .withFractionalSeconds]
            if let date = withFractional.date(from: text) {
                return date
            }
            let whole = ISO8601DateFormatter()
            if let date = whole.date(from: text) {
                return date
            }
            throw DecodingError.dataCorruptedError(
                in: container,
                debugDescription: "Expected ISO 8601 date, got \(text)"
            )
        }
        return decoder
    }
}
