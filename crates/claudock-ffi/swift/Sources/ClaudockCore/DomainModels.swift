import Foundation

// MARK: - Profiles & Configurations

public enum ProfileAuthKind: String, Codable, Hashable, Sendable, CaseIterable {
    case subscription
    case apiKey
    case consoleLogin
    case endpoint
    case vertex
    case codex

    public var isConsole: Bool { self == .apiKey || self == .consoleLogin }
    public var isEndpoint: Bool { self == .endpoint }
    public var tracksCredit: Bool { isConsole || self == .vertex }

    public var title: String {
        switch self {
        case .subscription: return "Claude subscription"
        case .apiKey: return "Console API key"
        case .consoleLogin: return "Console account (sign in)"
        case .endpoint: return "Third-party endpoint"
        case .vertex: return "Google Cloud Vertex AI"
        case .codex: return "Codex"
        }
    }
}

public enum EndpointError: Error, LocalizedError, Equatable, Sendable {
    case invalidBaseURL, invalidModel, invalidBehavesAs

    public var errorDescription: String? {
        switch self {
        case .invalidBaseURL:
            return "Use the endpoint's https URL, such as https://api.deepseek.com/anthropic: a host and optional path, without a user name, password, query, or fragment."
        case .invalidModel:
            return "Use one model id of letters, digits, and . _ : / - (at most 128 characters), optionally ending in [1m], such as deepseek-flash."
        case .invalidBehavesAs:
            return "--behaves-as takes the full id of a model Claude Code knows, such as claude-sonnet-4-6, or none; an alias such as sonnet does not work."
        }
    }
}

public struct EndpointConfiguration: Codable, Hashable, Sendable {
    public let baseURL: String
    public let model: String
    public let behavesAs: String?

    public init(baseURL: String, model: String, behavesAs: String? = nil) throws {
        self.baseURL = try Self.validatedBaseURL(baseURL)
        self.model = try Self.validatedModel(model)
        self.behavesAs = try behavesAs.map(Self.validatedBehavesAs)
    }

    init(kernel: KernelEndpoint) {
        self.baseURL = kernel.baseURL
        self.model = kernel.model
        self.behavesAs = kernel.behavesAs
    }

    func toKernel() -> KernelEndpoint {
        KernelEndpoint(baseURL: baseURL, model: model, behavesAs: behavesAs)
    }

    public var isOneMillionTokens: Bool { model.hasSuffix("[1m]") }
    public var baseModel: String { isOneMillionTokens ? String(model.dropLast(4)) : model }

    public var host: String {
        guard let components = URLComponents(string: baseURL), let host = components.host else { return baseURL }
        return components.port.map { "\(host):\($0)" } ?? host
    }

    public static func validatedBaseURL(_ raw: String) throws -> String {
        guard raw.utf8.count <= 2048,
              raw.unicodeScalars.allSatisfy({ (0x21...0x7E).contains($0.value) }),
              raw.lowercased().hasPrefix("https://"), !raw.contains("?"), !raw.contains("#"),
              !raw.dropFirst("https://".count).prefix(while: { $0 != "/" }).contains("@"),
              var components = URLComponents(string: raw), let host = components.host, !host.isEmpty,
              components.user == nil, components.password == nil, components.query == nil, components.fragment == nil,
              components.port.map({ (1...65_535).contains($0) }) ?? true else {
            throw EndpointError.invalidBaseURL
        }
        components.scheme = "https"
        components.host = host.lowercased()
        var path = components.percentEncodedPath
        while path.hasSuffix("/") { path.removeLast() }
        components.percentEncodedPath = path
        guard let normalized = components.string else { throw EndpointError.invalidBaseURL }
        return normalized
    }

    public static func validatedModel(_ raw: String) throws -> String {
        guard raw.utf8.count <= 128,
              raw.range(of: #"\A[A-Za-z0-9._:/-]+(\[1m\])?\z"#, options: .regularExpression) != nil else {
            throw EndpointError.invalidModel
        }
        return raw
    }

    public static func validatedBehavesAs(_ raw: String) throws -> String {
        guard raw.utf8.count <= 128,
              raw.range(of: #"\Aclaude-[a-z0-9][a-z0-9.-]*\z"#, options: .regularExpression) != nil else {
            throw EndpointError.invalidBehavesAs
        }
        return raw
    }
}

public struct VertexConfiguration: Codable, Hashable, Sendable {
    public let project: String
    public let region: String
    public let adc: String?

    public init(project: String, region: String, adc: String? = nil) throws {
        self.project = project
        self.region = region
        self.adc = adc
        guard isValid else {
            throw MonitorError.unsupported("Enter a valid Google Cloud project ID and Vertex region, such as my-project and us-east5.")
        }
    }

    init(kernel: KernelVertex) {
        self.project = kernel.project
        self.region = kernel.region
        self.adc = kernel.adc
    }

    func toKernel() -> KernelVertex {
        KernelVertex(project: project, region: region, adc: adc)
    }

    public var isValid: Bool {
        project.range(of: #"\A[a-z][a-z0-9-]{4,28}[a-z0-9]\z"#, options: .regularExpression) != nil &&
            region.range(of: #"\A[a-z0-9]+(?:-[a-z0-9]+)*\z"#, options: .regularExpression) != nil &&
            region.count <= 63
    }
}

public struct Profile: Identifiable, Codable, Hashable, Sendable {
    public var id: String { registryID ?? command }
    public let command: String
    public let configDirectory: String
    public let isVertex: Bool
    public let discoveryNote: String?
    public let registryID: String?
    public let managed: Bool
    public let authKind: ProfileAuthKind
    public let endpoint: EndpointConfiguration?
    public let vertex: VertexConfiguration?

    public var name: String {
        if command == "claude" { return "default" }
        if command.hasPrefix("claude-") { return String(command.dropFirst(7)) }
        if command.hasPrefix("codex-") { return String(command.dropFirst(6)) }
        return command
    }

    public var launchCommand: String {
        !isVertex && discoveryNote == nil && !configDirectory.isEmpty ? "claudock run \(command)" : command
    }

    public init(
        command: String,
        configDirectory: String,
        isVertex: Bool = false,
        discoveryNote: String? = nil,
        registryID: String? = nil,
        managed: Bool = false,
        authKind: ProfileAuthKind = .subscription,
        endpoint: EndpointConfiguration? = nil,
        vertex: VertexConfiguration? = nil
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

    public init(kernel: KernelProfile) {
        self.command = kernel.command
        self.configDirectory = kernel.configDirectory
        self.isVertex = kernel.isVertex
        self.discoveryNote = kernel.discoveryNote
        self.registryID = kernel.registryID
        self.managed = kernel.managed
        self.authKind = kernel.authKind.flatMap(ProfileAuthKind.init(rawValue:)) ?? .subscription
        self.endpoint = kernel.endpoint.map(EndpointConfiguration.init(kernel:))
        self.vertex = kernel.vertex.map(VertexConfiguration.init(kernel:))
    }

    public func toKernel() -> KernelProfile {
        KernelProfile(
            command: command,
            configDirectory: configDirectory,
            isVertex: isVertex,
            discoveryNote: discoveryNote,
            registryID: registryID,
            managed: managed,
            authKind: authKind == .subscription ? nil : authKind.rawValue,
            endpoint: endpoint?.toKernel(),
            vertex: vertex?.toKernel()
        )
    }
}

// MARK: - Subscription Plans & Usage

public enum SubscriptionPlan: String, Codable, Hashable, Sendable {
    case pro
    case max5x
    case max20x
    case maxUnknown
    case teamPremium
    case teamUnknown
    case enterprise
    case unknown

    public init(raw: String) {
        self = SubscriptionPlan(rawValue: raw) ?? .unknown
    }

    public var displayName: String {
        switch self {
        case .pro: return "Pro"
        case .max5x: return "Max 5×"
        case .max20x: return "Max 20×"
        case .maxUnknown: return "Max (tier unknown)"
        case .teamPremium: return "Team Premium"
        case .teamUnknown: return "Team (tier unknown)"
        case .enterprise: return "Enterprise"
        case .unknown: return "Plan unknown"
        }
    }

    public var explanation: String {
        switch self {
        case .maxUnknown: return "Claude reports Max, but its subtype is missing or unrecognized."
        case .teamUnknown: return "Claude reports Team, but the available metadata does not identify a verified Standard or Premium seat."
        case .unknown: return "The available Claude credential does not identify a recognized subscription plan."
        default: return "Based on Claude's subscription and rate-limit metadata."
        }
    }
}

public enum MonitorError: Error, LocalizedError, Equatable, Sendable {
    case noCredentials, keychainLocked, expired, unauthorized, rateLimited(Date?), network, invalidResponse, server(Int), unsupported(String)
    case loginRequired, permissionDenied, refreshBusy, credentialChanged, credentialWriteFailed, refreshFailed
    case refreshUncertain, usageBusy

    public init(kernelError: KernelError) {
        switch kernelError.code {
        case "no_credentials": self = .noCredentials
        case "keychain_locked": self = .keychainLocked
        case "expired": self = .expired
        case "unauthorized": self = .unauthorized
        case "rate_limited": self = .rateLimited(kernelError.retryAt)
        case "network": self = .network
        case "invalid_response": self = .invalidResponse
        case "server": self = .server(kernelError.statusCode ?? 500)
        case "login_required": self = .loginRequired
        case "permission_denied": self = .permissionDenied
        case "refresh_busy": self = .refreshBusy
        case "credential_changed": self = .credentialChanged
        case "credential_write_failed": self = .credentialWriteFailed
        case "refresh_failed": self = .refreshFailed
        case "refresh_uncertain": self = .refreshUncertain
        case "usage_busy": self = .usageBusy
        default: self = .unsupported(kernelError.message)
        }
    }

    public var errorDescription: String? {
        switch self {
        case .noCredentials: return "Sign in to this Claude profile to see usage."
        case .keychainLocked: return "Keychain access unavailable. Unlock your Mac and refresh."
        case .expired: return "Access token expired. Open Claudock or this Claude profile to renew it."
        case .unauthorized: return "Claude rejected the renewed access token. Open this profile to check its login."
        case .loginRequired: return "This login cannot be renewed. Re-login in Manage profiles."
        case .permissionDenied: return "This credential cannot read usage. Check the account's access in Claude Code."
        case .refreshBusy: return "Credential update is busy. Try again or open this profile in Claude Code."
        case .credentialChanged: return "Credentials changed during renewal. Refresh to read the current login."
        case .credentialWriteFailed: return "Could not update saved credentials. Unlock Keychain or open this profile in Claude Code."
        case .refreshFailed: return "Could not renew the access token. Claudock will retry after a cooldown."
        case .refreshUncertain: return "The last renewal could not be confirmed. Open this profile in Claude Code or re-login."
        case .rateLimited: return "Claude is limiting requests. Refresh will retry after a cooldown."
        case .usageBusy: return "Another Claudock process is reading usage. Try again in a moment."
        case .network: return "Cannot reach Claude. Keeping the last reading."
        case .invalidResponse: return "Claude returned an unrecognized usage response."
        case .server(let code): return "Claude usage is unavailable (HTTP \(code))."
        case .unsupported(let note): return note
        }
    }
}

public struct UsageWindow: Identifiable, Codable, Equatable, Sendable {
    public let id: String
    public let title: String
    public let percent: Double
    public let resetsAt: Date?

    public var fraction: Double { min(1, max(0, percent / 100)) }

    public init(id: String, title: String, percent: Double, resetsAt: Date?) {
        self.id = id
        self.title = title
        self.percent = percent
        self.resetsAt = resetsAt
    }

    init(kernel: KernelUsageWindow) {
        self.id = kernel.id
        self.title = kernel.title
        self.percent = kernel.percent
        self.resetsAt = kernel.resetsAt
    }

    public func elapsedFraction(at now: Date) -> Double? {
        guard let resetsAt else { return nil }
        let duration: TimeInterval
        if id == "five_hour" || id.hasPrefix("session") || title.hasPrefix("5-hour") {
            duration = 5 * 3600
        } else if id.hasPrefix("seven_day") || id.hasPrefix("weekly") || title.hasPrefix("Weekly") {
            duration = 7 * 24 * 3600
        } else {
            return nil
        }
        return min(1, max(0, 1 - resetsAt.timeIntervalSince(now) / duration))
    }
}

public struct UsageDisplayWindows: Equatable, Sendable {
    public let session: UsageWindow?
    public let weekly: UsageWindow?
    public let fable: UsageWindow?
    public let others: [UsageWindow]
}

public struct UsageHeadroom: Equatable, Sendable {
    public let percentLeft: Double
    public let window: UsageWindow
    public let availableAgain: Date?
    public var isFull: Bool { percentLeft <= 0 }
}

public struct UsageSnapshot: Codable, Equatable, Sendable {
    public let windows: [UsageWindow]
    public let fetchedAt: Date
    public let extraUsageEnabled: Bool
    public let extraUsagePercent: Double?

    public init(
        windows: [UsageWindow],
        fetchedAt: Date = Date(),
        extraUsageEnabled: Bool = false,
        extraUsagePercent: Double? = nil
    ) {
        self.windows = windows
        self.fetchedAt = fetchedAt
        self.extraUsageEnabled = extraUsageEnabled
        self.extraUsagePercent = extraUsagePercent
    }

    public var peak: Double? { windows.map(\.percent).max() }

    public var displayWindows: UsageDisplayWindows {
        let fable = windows.indices.filter {
            windows[$0].title.range(
                of: #"\bFable(?:[ \t]*[0-9]+(?:\.[0-9]+)*)?\b"#,
                options: [.caseInsensitive, .regularExpression]
            ) != nil
        }.sorted { firstIndex, secondIndex in
            let first = windows[firstIndex], second = windows[secondIndex]
            if first.percent != second.percent { return first.percent > second.percent }
            let firstTitle = first.title.lowercased(), secondTitle = second.title.lowercased()
            if firstTitle != secondTitle { return firstTitle < secondTitle }
            let firstReset = first.resetsAt ?? .distantFuture, secondReset = second.resetsAt ?? .distantFuture
            if firstReset != secondReset { return firstReset < secondReset }
            return first.id < second.id
        }.first
        let session = windows.indices.first {
            let window = windows[$0]
            return $0 != fable && (window.id == "five_hour" || window.id.hasPrefix("session-") || window.title == "5-hour session")
        }
        let weekly = windows.indices.first {
            let window = windows[$0]
            return $0 != fable && $0 != session && (window.id == "seven_day" || window.id.hasPrefix("weekly_all-") || window.title == "Weekly · all models")
        }
        let selected = Set([session, weekly, fable].compactMap { $0 })
        return UsageDisplayWindows(
            session: session.map { windows[$0] },
            weekly: weekly.map { windows[$0] },
            fable: fable.map { windows[$0] },
            others: windows.indices.filter { !selected.contains($0) }.map { windows[$0] }
        )
    }

    public var preferredLaunchWindow: UsageWindow? {
        let display = displayWindows
        return display.fable ?? display.session ?? display.weekly ?? display.others.first
    }

    public var governingWindows: [UsageWindow] {
        let display = displayWindows
        let main = [display.session, display.weekly, display.fable].compactMap { $0 }
        return main.isEmpty ? windows : main
    }

    public func headroom(at now: Date) -> UsageHeadroom? {
        let effective = governingWindows.map { window -> (UsageWindow, Double) in
            (window, window.resetsAt.map { $0 <= now } == true ? 0 : window.percent)
        }
        guard let tightest = effective.max(by: { $0.1 < $1.1 }) else { return nil }
        let full = effective.filter { $0.1 >= 100 }.map(\.0)
        let again = full.isEmpty || full.contains(where: { $0.resetsAt == nil }) ? nil : full.compactMap(\.resetsAt).max()
        return UsageHeadroom(percentLeft: max(0, 100 - tightest.1), window: tightest.0, availableAgain: again)
    }

    public static func parseDate(_ value: Any?) -> Date? {
        guard let string = value as? String else { return nil }
        let formatter = ISO8601DateFormatter()
        formatter.formatOptions = [.withInternetDateTime, .withFractionalSeconds]
        if let d = formatter.date(from: string) { return d }
        formatter.formatOptions = [.withInternetDateTime]
        return formatter.date(from: string)
    }
}

public struct UsageReading: Equatable, Sendable {
    public let plan: SubscriptionPlan
    public let snapshot: UsageSnapshot

    public init(plan: SubscriptionPlan, snapshot: UsageSnapshot) {
        self.plan = plan
        self.snapshot = snapshot
    }

    init(kernel: KernelUsageReading) {
        self.plan = SubscriptionPlan(raw: kernel.plan)
        self.snapshot = UsageSnapshot(
            windows: kernel.windows.map(UsageWindow.init(kernel:)),
            fetchedAt: kernel.fetchedAt,
            extraUsageEnabled: kernel.extraUsageEnabled,
            extraUsagePercent: kernel.extraUsagePercent
        )
    }
}

public enum UsageResult: Equatable, Sendable {
    case current(UsageReading)
    case cached(UsageReading, MonitorError)
    case failed(MonitorError)

    init(kernel: KernelFetchRowResult) {
        switch kernel.kind {
        case "current":
            if let reading = kernel.reading {
                self = .current(UsageReading(kernel: reading))
            } else {
                self = .failed(.invalidResponse)
            }
        case "cached":
            let err = kernel.error.map(MonitorError.init(kernelError:)) ?? .network
            if let reading = kernel.reading {
                self = .cached(UsageReading(kernel: reading), err)
            } else {
                self = .failed(err)
            }
        default:
            let err = kernel.error.map(MonitorError.init(kernelError:)) ?? .invalidResponse
            self = .failed(err)
        }
    }
}

public struct UsageCacheEntry: Equatable, Sendable {
    public let reading: UsageReading?
    public let retryAt: Date?
    public let rateLimits: Int

    public init(reading: UsageReading?, retryAt: Date?, rateLimits: Int = 0) {
        self.reading = reading
        self.retryAt = retryAt
        self.rateLimits = rateLimits
    }

    init(kernel: KernelUsageCacheEntry) {
        self.reading = kernel.reading.map(UsageReading.init(kernel:))
        self.retryAt = kernel.retryAt
        self.rateLimits = kernel.rateLimits ?? 0
    }
}

public struct UsageRow: Equatable, Sendable {
    public var snapshot: UsageSnapshot?
    public var plan: SubscriptionPlan?
    public var error: MonitorError?
    public var retryAt: Date?

    public init(
        snapshot: UsageSnapshot? = nil,
        plan: SubscriptionPlan? = nil,
        error: MonitorError? = nil,
        retryAt: Date? = nil
    ) {
        self.snapshot = snapshot
        self.plan = plan
        self.error = error
        self.retryAt = retryAt
    }

    public mutating func merge(_ entry: UsageCacheEntry) {
        if let reading = entry.reading, reading.snapshot.fetchedAt > snapshot?.fetchedAt ?? .distantPast {
            snapshot = reading.snapshot
            plan = reading.plan
            error = nil
        }
        if let retry = entry.retryAt, retry > retryAt ?? .distantPast {
            retryAt = retry
            error = .rateLimited(retry)
        }
    }

    public func isCoolingDown(at now: Date) -> Bool {
        retryAt.map { $0 > now } ?? false
    }

    public mutating func apply(_ result: UsageResult) {
        switch result {
        case .current(let reading):
            snapshot = reading.snapshot
            plan = reading.plan
            error = nil
        case .cached(let reading, let reason):
            if reading.snapshot.fetchedAt > snapshot?.fetchedAt ?? .distantPast {
                snapshot = reading.snapshot
                plan = reading.plan
            }
            error = reason
        case .failed(let reason):
            error = reason
        }
        if case .rateLimited(let retry)? = error { retryAt = retry } else { retryAt = nil }
    }
}

public enum UsageCache {
    public static func entries(
        for profiles: [Profile],
        home: String = NSHomeDirectory(),
        now: Date = Date()
    ) -> [String: UsageCacheEntry] {
        guard let cache = try? ClaudockKernel.readUsageCache(home: home, now: now) else {
            return [:]
        }
        var out: [String: UsageCacheEntry] = [:]
        for profile in profiles where !profile.isVertex && profile.discoveryNote == nil && profile.authKind == .subscription {
            let svc = CredentialStore.serviceName(for: profile)
            if let entry = cache.profiles[svc] {
                out[profile.id] = UsageCacheEntry(kernel: entry)
            }
        }
        return out
    }
}

public enum AccountAvailability: String, CaseIterable, Sendable {
    case available
    case nearLimit
    case full
    case attention
    case untracked

    public static let nearLimitPercent: Double = 10

    public var title: String {
        switch self {
        case .available: return "Available"
        case .nearLimit: return "Near limit"
        case .full: return "Full"
        case .attention: return "Needs attention"
        case .untracked: return "Not tracked"
        }
    }

    public var hasRoom: Bool { self == .available || self == .nearLimit }

    public static func needsSignIn(_ error: MonitorError) -> Bool {
        [.loginRequired, .unauthorized, .noCredentials, .expired, .refreshUncertain, .permissionDenied].contains(error)
    }

    public static func classify(
        profile: Profile,
        snapshot: UsageSnapshot?,
        error: MonitorError?,
        credit: APICreditStatus?,
        creditFailed: Bool = false,
        hasInferenceToken: Bool = false,
        now: Date
    ) -> AccountAvailability {
        if profile.isVertex || profile.discoveryNote != nil || profile.authKind.isEndpoint || profile.authKind == .codex {
            return .untracked
        }
        if profile.authKind.tracksCredit {
            if creditFailed { return .attention }
            guard let credit else { return .untracked }
            if credit.left <= 0 { return .full }
            return credit.isLow ? .nearLimit : .available
        }
        if let error, needsSignIn(error) {
            return (profile.authKind == .subscription && hasInferenceToken) ? .untracked : .attention
        }
        guard let headroom = snapshot?.headroom(at: now) else { return error == nil ? .untracked : .attention }
        if headroom.isFull { return .full }
        return headroom.percentLeft < nearLimitPercent ? .nearLimit : .available
    }
}

// MARK: - Console Credit

public enum APICreditError: Error, LocalizedError, Equatable, Sendable {
    case invalidAmount
    case message(String)

    public var errorDescription: String? {
        switch self {
        case .invalidAmount:
            return "Enter the credit in US dollars, such as 200 or 187.42: from 0 to 1,000,000, with at most two decimals."
        case .message(let text):
            return text
        }
    }
}

public enum APICreditAmount {
    public static let maximum: Decimal = 1_000_000

    public static func parse(_ text: String) throws -> Decimal {
        guard text.utf8.count <= 32,
              text.range(of: #"\A[0-9]+(\.[0-9]{1,2})?\z"#, options: .regularExpression) != nil,
              let value = Decimal(string: text, locale: Locale(identifier: "en_US_POSIX")),
              value <= maximum else {
            throw APICreditError.invalidAmount
        }
        return value
    }

    static func formatPOSIX(_ value: Decimal) -> String {
        var input = value
        var rounded = Decimal()
        NSDecimalRound(&rounded, &input, 2, .plain)
        let formatter = NumberFormatter()
        formatter.locale = Locale(identifier: "en_US_POSIX")
        formatter.numberStyle = .decimal
        formatter.usesGroupingSeparator = false
        formatter.minimumIntegerDigits = 1
        formatter.minimumFractionDigits = 0
        formatter.maximumFractionDigits = 2
        return formatter.string(from: NSDecimalNumber(decimal: rounded)) ?? "\(rounded)"
    }
}

public struct APICreditStatus: Equatable, Sendable {
    public static let plan = "Console API"
    public let balance: Decimal
    public let spent: Decimal
    public let asOf: Date

    public init(balance: Decimal, spent: Decimal, asOf: Date) {
        self.balance = balance
        self.spent = spent
        self.asOf = asOf
    }

    public init(kernel: KernelCreditStatus) {
        let locale = Locale(identifier: "en_US_POSIX")
        self.balance = Decimal(string: kernel.balance, locale: locale) ?? 0
        self.spent = Decimal(string: kernel.spent, locale: locale) ?? 0
        self.asOf = kernel.asOf
    }

    public var left: Decimal { max(0, balance - spent) }
    public var usedPercent: Decimal { balance > 0 ? spent / balance * 100 : 100 }
    public var fraction: Double { balance > 0 ? min(1, max(0, NSDecimalNumber(decimal: spent / balance).doubleValue)) : 1 }
    public var isLow: Bool {
        let remaining = balance - spent
        return remaining < 5 || remaining * 10 < balance
    }
    public var leftText: String { Self.dollars(left) }
    public var balanceText: String { Self.dollars(balance) }
    public var usedPercentText: String { Self.fixed(usedPercent, grouping: false) }
    public var usageWindow: String { "Credit · \(leftText) of \(balanceText) left" }

    static func dollars(_ value: Decimal) -> String { "$" + fixed(value, grouping: true) }

    static func fixed(_ value: Decimal, grouping: Bool) -> String {
        var input = value, rounded = Decimal()
        NSDecimalRound(&rounded, &input, 2, .plain)
        let formatter = NumberFormatter()
        formatter.locale = Locale(identifier: "en_US_POSIX")
        formatter.numberStyle = .decimal
        formatter.usesGroupingSeparator = grouping
        formatter.groupingSeparator = ","
        formatter.groupingSize = 3
        formatter.minimumIntegerDigits = 1
        formatter.minimumFractionDigits = 2
        formatter.maximumFractionDigits = 2
        return formatter.string(from: NSDecimalNumber(decimal: rounded)) ?? "\(rounded)"
    }
}

public enum APICreditStore {
    public static func status(profile: Profile, home: String = NSHomeDirectory()) throws -> APICreditStatus? {
        try ClaudockKernel.getCreditStatus(profile: profile.toKernel(), home: home)
            .map(APICreditStatus.init(kernel:))
    }

    public static func setBalance(
        _ amount: Decimal,
        profile: Profile,
        home: String = NSHomeDirectory()
    ) throws -> APICreditStatus {
        let text = APICreditAmount.formatPOSIX(amount)
        let status = try ClaudockKernel.setCreditBalance(text, profile: profile.toKernel(), home: home)
        return APICreditStatus(kernel: status)
    }
}

// MARK: - Secrets & MintTokenFlow

public struct ConsoleAPIKey: Equatable, Sendable, CustomStringConvertible, CustomDebugStringConvertible, CustomReflectable {
    let rawInput: String

    public init(parsing raw: String) throws {
        let trimmed = raw.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !trimmed.isEmpty, raw.utf8.count <= 4096 else {
            throw KernelError(
                code: "invalid_key",
                message: "Enter a Console API key that starts with sk-ant- (for example sk-ant-api03-… or sk-ant-usr-…), or one complete export ANTHROPIC_API_KEY assignment. Do not include other commands."
            )
        }
        self.rawInput = raw
    }

    public var description: String { "Console API key" }
    public var debugDescription: String { description }
    public var customMirror: Mirror { Mirror(self, children: [:]) }
}

public enum APIKeyStore {
    public static func isSaved(profile: Profile, home: String = NSHomeDirectory()) throws -> Bool {
        try ClaudockKernel.apiKeyStatus(profile: profile.toKernel(), home: home).saved
    }

    public static func save(_ key: ConsoleAPIKey, profile: Profile, home: String = NSHomeDirectory()) throws {
        try ClaudockKernel.saveAPIKey(key.rawInput, profile: profile.toKernel(), home: home)
    }
}

public struct EndpointAPIKey: Equatable, Sendable, CustomStringConvertible, CustomDebugStringConvertible, CustomReflectable {
    let rawInput: String

    public init(parsing raw: String) throws {
        let trimmed = raw.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !trimmed.isEmpty, raw.utf8.count <= 4096 else {
            throw KernelError(
                code: "invalid_key",
                message: "Enter the endpoint's API key: one value of printable characters without spaces or quotes, at most 512, or one export NAME=value line. Do not include other lines or commands."
            )
        }
        self.rawInput = raw
    }

    public var description: String { "Endpoint API key" }
    public var debugDescription: String { description }
    public var customMirror: Mirror { Mirror(self, children: [:]) }
}

public enum EndpointKeyStore {
    public static func isSaved(profile: Profile, home: String = NSHomeDirectory()) throws -> Bool {
        try ClaudockKernel.endpointKeyStatus(profile: profile.toKernel(), home: home).saved
    }

    public static func save(_ key: EndpointAPIKey, profile: Profile, home: String = NSHomeDirectory()) throws {
        try ClaudockKernel.saveEndpointKey(key.rawInput, profile: profile.toKernel(), home: home)
    }
}

public enum ConsoleLogin {
    public static func isSignedIn(profile: Profile, home: String = NSHomeDirectory()) throws -> Bool {
        try ClaudockKernel.consoleLoginStatus(profile: profile.toKernel(), home: home).signedIn
    }

    public static func organizationName(profile: Profile, home: String = NSHomeDirectory()) -> String? {
        try? ClaudockKernel.consoleLoginStatus(profile: profile.toKernel(), home: home).organizationName
    }
}

public enum MintTokenError: Error, LocalizedError, Equatable, Sendable {
    case unsupportedProfile, loginRequired, invalidCode, stateMismatch, invalidResponse
    case accountMismatch, accountChanged, identityUnavailable, network, exchangeFailed
    case keychainUnavailable, keychainWriteFailed, keychainDeleteFailed, tokenTooLarge
    case invalidToken, invalidExpiry, tokenExpired

    init(kernelError: KernelError) {
        switch kernelError.code {
        case "unsupported_profile": self = .unsupportedProfile
        case "login_required": self = .loginRequired
        case "invalid_code": self = .invalidCode
        case "state_mismatch": self = .stateMismatch
        case "invalid_response": self = .invalidResponse
        case "account_mismatch": self = .accountMismatch
        case "account_changed": self = .accountChanged
        case "identity_unavailable": self = .identityUnavailable
        case "network": self = .network
        case "exchange_failed": self = .exchangeFailed
        case "keychain_unavailable": self = .keychainUnavailable
        case "keychain_write_failed": self = .keychainWriteFailed
        case "keychain_delete_failed": self = .keychainDeleteFailed
        case "token_too_large": self = .tokenTooLarge
        case "invalid_token": self = .invalidToken
        case "invalid_expiry": self = .invalidExpiry
        case "token_expired": self = .tokenExpired
        default: self = .invalidResponse
        }
    }

    public var errorDescription: String? {
        switch self {
        case .unsupportedProfile: return "Choose a supported Claude subscription profile."
        case .loginRequired: return "Sign in to this profile with Claude Code first, then create its inference token."
        case .invalidCode: return "Paste the complete authorization code, including its #state suffix."
        case .stateMismatch: return "This code belongs to a different sign-in attempt. Open the browser again and use the new code."
        case .invalidResponse: return "The inference token or its saved information is invalid. Replace the token or restart browser authorization."
        case .accountMismatch: return "The account information does not match this profile. Use the matching account or replace its token."
        case .accountChanged: return "This profile's login changed while saving its token. Try again with the current account."
        case .identityUnavailable: return "Claude did not return a verifiable account identity. Keep using the normal Claude Code login."
        case .network: return "Could not complete authorization with Claude. Open the browser again to retry."
        case .exchangeFailed: return "Claude rejected this authorization. Open the browser again and use a fresh code."
        case .keychainUnavailable: return "The inference token's Keychain item is unavailable. Unlock your Mac and try again."
        case .keychainWriteFailed: return "The inference token could not be saved and verified in Keychain. Your existing Claude login was preserved."
        case .keychainDeleteFailed: return "The inference token could not be deleted from Keychain. Unlock your Mac and try again."
        case .tokenTooLarge: return "This token exceeds the supported secure storage size. Your existing Claude login was preserved."
        case .invalidToken: return "Paste the raw sk-ant-oat01- token, or one complete export CLAUDE_CODE_OAUTH_TOKEN assignment. Do not include other commands."
        case .invalidExpiry: return "The token expiration date is invalid. Leave it unknown unless you know the actual expiration."
        case .tokenExpired: return "The imported inference token has expired. Replace it in Manage token."
        }
    }
}

public enum MintTokenProvenance: String, Codable, Equatable, Sendable {
    case browser, pasted
}

public struct MintToken: Equatable, Sendable {
    public let expiresAt: Date?
    public let provenance: MintTokenProvenance
    public let identityVerified: Bool

    public init(expiresAt: Date?, provenance: MintTokenProvenance, identityVerified: Bool) {
        self.expiresAt = expiresAt
        self.provenance = provenance
        self.identityVerified = identityVerified
    }
}

public enum MintTokenStatus: Equatable, Sendable {
    case notConfigured
    case active(expiresAt: Date)
    case expired(expiresAt: Date)
    case imported(expiresAt: Date?)

    init(kernel: KernelMintTokenStatus) {
        switch kernel.status {
        case "active":
            if let exp = kernel.expiresAt { self = .active(expiresAt: exp) } else { self = .notConfigured }
        case "expired":
            if let exp = kernel.expiresAt { self = .expired(expiresAt: exp) } else { self = .notConfigured }
        case "pasted-unverified":
            self = .imported(expiresAt: kernel.expiresAt)
        default:
            self = .notConfigured
        }
    }
}

public struct MintTokenFlow: Sendable {
    public let flowID: String
    public let authorizationURL: URL
    private let home: String

    public init(profile: Profile, home: String = NSHomeDirectory()) throws {
        do {
            let started = try ClaudockKernel.mintTokenFlowStart(profile: profile.toKernel(), home: home)
            guard let url = URL(string: started.authorizationURL) else {
                throw MintTokenError.invalidResponse
            }
            self.flowID = started.flowId
            self.authorizationURL = url
            self.home = home
        } catch let error as KernelError {
            throw MintTokenError(kernelError: error)
        }
    }

    public func finish(pastedCode: String) async throws -> MintToken {
        let id = flowID
        let homeDir = home
        return try await Task.detached(priority: .userInitiated) {
            do {
                let res = try ClaudockKernel.mintTokenFlowFinish(flowID: id, pastedCode: pastedCode, home: homeDir)
                let provenance = MintTokenProvenance(rawValue: res.provenance) ?? .browser
                return MintToken(expiresAt: res.expiresAt, provenance: provenance, identityVerified: res.identityVerified)
            } catch let error as KernelError {
                throw MintTokenError(kernelError: error)
            }
        }.value
    }
}

public enum MintTokenStore {
    public static func status(
        profile: Profile,
        home: String = NSHomeDirectory(),
        now: Date = Date()
    ) throws -> MintTokenStatus {
        do {
            let status = try ClaudockKernel.mintTokenStatus(profile: profile.toKernel(), home: home, now: now)
            return MintTokenStatus(kernel: status)
        } catch let error as KernelError {
            throw MintTokenError(kernelError: error)
        }
    }

    public static func importToken(
        raw: String,
        profile: Profile,
        expiresAt: Date? = nil,
        home: String = NSHomeDirectory()
    ) throws -> MintToken {
        do {
            let status = try ClaudockKernel.importMintToken(
                raw,
                profile: profile.toKernel(),
                expiresAt: expiresAt,
                home: home
            )
            return MintToken(expiresAt: status.expiresAt, provenance: .pasted, identityVerified: status.identityVerified)
        } catch let error as KernelError {
            throw MintTokenError(kernelError: error)
        }
    }

    public static func delete(profile: Profile, home: String = NSHomeDirectory()) throws -> Bool {
        do {
            return try ClaudockKernel.deleteMintToken(profile: profile.toKernel(), home: home).deleted
        } catch let error as KernelError {
            throw MintTokenError(kernelError: error)
        }
    }
}

public struct ProfileKeychainItem: Equatable, Sendable {
    public let kind: String
    public let service: String
    public let title: String
    public let deleteCommand: String

    init(kernel: KernelKeychainItem) {
        self.kind = kernel.kind
        self.service = kernel.service
        self.title = kernel.title
        self.deleteCommand = kernel.deleteCommand
    }
}

public struct ProfileKeychainLookup: Equatable, Sendable {
    public let existing: [ProfileKeychainItem]
    public let unchecked: [ProfileKeychainItem]

    init(kernel: KernelKeychainLookup) {
        self.existing = kernel.existing.map(ProfileKeychainItem.init(kernel:))
        self.unchecked = kernel.unchecked.map(ProfileKeychainItem.init(kernel:))
    }
}

public enum ProfileKeychainItems {
    public static func lookup(for profile: Profile, home: String = NSHomeDirectory()) -> ProfileKeychainLookup {
        guard let res = try? ClaudockKernel.lookupProfileKeychainItems(profile: profile.toKernel(), home: home) else {
            return ProfileKeychainLookup(kernel: KernelKeychainLookup(existing: [], unchecked: []))
        }
        return ProfileKeychainLookup(kernel: res)
    }
}

// MARK: - Credentials, ProfileStore, ProfileManager, Shell, Policy, Launch

public enum CredentialStore {
    public static func serviceName(for profile: Profile) -> String {
        (try? ClaudockKernel.serviceName(command: profile.command, configDirectory: profile.configDirectory))
            ?? "Claude Code-credentials"
    }

    public static func details(
        for profile: Profile,
        includePlan: Bool = true,
        home: String = NSHomeDirectory()
    ) -> (email: String?, plan: SubscriptionPlan?) {
        guard let res = try? ClaudockKernel.credentialDetails(
            profile: profile.toKernel(),
            home: home,
            includePlan: includePlan
        ) else {
            return (nil, nil)
        }
        return (res.email, res.plan.map(SubscriptionPlan.init(raw:)))
    }

    public static func email(for profile: Profile, home: String = NSHomeDirectory()) -> String? {
        details(for: profile, includePlan: false, home: home).email
    }
}

public enum ProfileStore {
    public static func load(home: String = NSHomeDirectory()) throws -> [Profile] {
        try ClaudockKernel.listProfiles(home: home).map(Profile.init(kernel:))
    }

    public static func importShellProfiles(home: String = NSHomeDirectory()) throws -> [Profile] {
        try ClaudockKernel.importShellProfiles(home: home).map(Profile.init(kernel:))
    }
}

public enum ProfileManager {
    public static func add(
        name: String,
        configDirectory: String? = nil,
        home: String = NSHomeDirectory()
    ) throws -> Profile {
        Profile(kernel: try ClaudockKernel.addProfile(name: name, configDirectory: configDirectory, home: home))
    }

    public static func addAPIKeyProfile(
        name: String,
        apiKey: ConsoleAPIKey,
        configDirectory: String? = nil,
        home: String = NSHomeDirectory()
    ) throws -> Profile {
        Profile(
            kernel: try ClaudockKernel.addAPIKeyProfile(
                name: name,
                apiKey: apiKey.rawInput,
                configDirectory: configDirectory,
                home: home
            )
        )
    }

    public static func addConsoleLoginProfile(
        name: String,
        configDirectory: String? = nil,
        home: String = NSHomeDirectory()
    ) throws -> Profile {
        Profile(
            kernel: try ClaudockKernel.addConsoleLoginProfile(
                name: name,
                configDirectory: configDirectory,
                home: home
            )
        )
    }

    public static func addVertexProfile(
        name: String,
        vertex: VertexConfiguration,
        configDirectory: String? = nil,
        home: String = NSHomeDirectory()
    ) throws -> Profile {
        Profile(
            kernel: try ClaudockKernel.addVertexProfile(
                name: name,
                project: vertex.project,
                region: vertex.region,
                adc: vertex.adc,
                configDirectory: configDirectory,
                home: home
            )
        )
    }

    public static func rename(
        profile: Profile,
        to newName: String,
        home: String = NSHomeDirectory()
    ) throws -> Profile {
        Profile(kernel: try ClaudockKernel.renameProfile(profile.toKernel(), to: newName, home: home))
    }

    public static func remove(profile: Profile, home: String = NSHomeDirectory()) throws {
        try ClaudockKernel.removeProfile(profile.toKernel(), home: home)
    }

    public static func syncSharedProfiles(
        home: String = NSHomeDirectory(),
        dryRun: Bool = false,
        syncMcpOAuth: Bool = true
    ) throws -> SharedWorkspaceSyncReport {
        SharedWorkspaceSyncReport(
            kernel: try ClaudockKernel.syncSharedProfiles(
                home: home,
                dryRun: dryRun,
                syncMcpOAuth: syncMcpOAuth
            )
        )
    }
}

public struct SharedWorkspaceSyncReport: Equatable, Sendable {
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

    init(kernel: KernelSharedWorkspaceSyncReport) {
        self.dryRun = kernel.dryRun
        self.profilesScanned = kernel.profilesScanned
        self.linksCreated = kernel.linksCreated
        self.entriesMerged = kernel.entriesMerged
        self.backupsCreated = kernel.backupsCreated
        self.claudeJsonUpdated = kernel.claudeJsonUpdated
        self.mcpOAuthUpdated = kernel.mcpOAuthUpdated
        self.backupDirectory = kernel.backupDirectory
        self.mcpOAuthServers = kernel.mcpOAuthServers
        self.warnings = kernel.warnings
    }
}

public enum ShellIntegration {
    public static func status(home: String = NSHomeDirectory()) throws -> Bool {
        try ClaudockKernel.shellStatus(home: home)
    }

    public static func enable(cliPath: String, home: String = NSHomeDirectory()) throws {
        try ClaudockKernel.shellEnable(cliPath: cliPath, home: home)
    }

    public static func disable(home: String = NSHomeDirectory()) throws {
        try ClaudockKernel.shellDisable(home: home)
    }

    public static func upgradeIfEnabled(home: String = NSHomeDirectory()) throws -> Bool {
        try ClaudockKernel.shellUpgradeIfEnabled(home: home)
    }
}

public enum InferenceTokenPolicy {
    public static func isRequired(home: String = NSHomeDirectory()) -> Bool {
        (try? ClaudockKernel.isInferenceTokenRequired(home: home)) ?? false
    }

    public static func setRequired(_ required: Bool, home: String = NSHomeDirectory()) throws {
        try ClaudockKernel.setInferenceTokenRequired(required, home: home)
    }
}

public enum ClaudeExecutable {
    public static let preferencesDomain = "io.github.claudeusage.ClaudeUsage"

    private static var preferences: UserDefaults? {
        Bundle.main.bundleIdentifier == preferencesDomain
            ? UserDefaults.standard
            : UserDefaults(suiteName: preferencesDomain)
    }

    public static func find(
        environment: [String: String] = ProcessInfo.processInfo.environment,
        customPath: String? = nil,
        home: String = NSHomeDirectory()
    ) -> String? {
        let configured = customPath ?? preferences?.string(forKey: "claudeExecutable")
        return try? ClaudockKernel.findClaudeExecutable(
            home: home,
            pathEnv: environment["PATH"],
            customPath: configured
        )
    }
}

public enum LaunchCommand {
    public static func quote(_ value: String) -> String {
        "'" + value.replacingOccurrences(of: "'", with: "'\\''") + "'"
    }

    public static func script(
        profile: Profile,
        executable: String,
        arguments: [String],
        workingDirectory: String
    ) throws -> String {
        do {
            return try ClaudockKernel.launchScript(
                profile: profile.toKernel(),
                executable: executable,
                arguments: arguments,
                workingDirectory: workingDirectory
            )
        } catch let error as KernelError {
            throw MonitorError(kernelError: error)
        }
    }
}

// MARK: - Coordinated UsageFetcher & AccountReading

public struct AccountReading: Equatable, Sendable {
    public var email: String?
    public var plan: SubscriptionPlan?
    public var usage: UsageResult?
    public var error: MonitorError?
    public var credit: APICreditStatus?
    public var creditError: String?
    public var organization: String?
    public var hasInferenceToken: Bool

    public init(
        email: String? = nil,
        plan: SubscriptionPlan? = nil,
        usage: UsageResult? = nil,
        error: MonitorError? = nil,
        credit: APICreditStatus? = nil,
        creditError: String? = nil,
        organization: String? = nil,
        hasInferenceToken: Bool = false
    ) {
        self.email = email
        self.plan = plan
        self.usage = usage
        self.error = error
        self.credit = credit
        self.creditError = creditError
        self.organization = organization
        self.hasInferenceToken = hasInferenceToken
    }

    init(kernel: KernelAccountReading) {
        self.email = kernel.email
        self.plan = kernel.plan.map(SubscriptionPlan.init(raw:))
        self.usage = kernel.usage.map(UsageResult.init(kernel:))
        self.error = kernel.error.map(MonitorError.init(kernelError:))
        self.credit = kernel.credit.map(APICreditStatus.init(kernel:))
        self.creditError = kernel.creditError
        self.organization = kernel.organization
        self.hasInferenceToken = kernel.hasInferenceToken
    }
}

public final class UsageFetcher: @unchecked Sendable {
    private let home: String
    private let lockWaitSecs: UInt64
    private let lock = NSLock()
    private var fetcherID: String?

    public init(home: String = NSHomeDirectory(), lockWait: TimeInterval = 30) {
        self.home = home
        self.lockWaitSecs = UInt64(max(0, lockWait.rounded()))
        self.fetcherID = try? ClaudockKernel.usageFetcherStart(home: home, lockWaitSecs: lockWaitSecs)
    }

    deinit {
        finish()
    }

    public func readAccount(
        _ profile: Profile,
        maxAge: TimeInterval,
        renew: Bool = true
    ) -> AccountReading {
        lock.lock()
        let fid = fetcherID
        lock.unlock()
        let maxAgeSecs = UInt64(max(0, maxAge.rounded()))
        do {
            let result = try ClaudockKernel.readAccount(
                profile: profile.toKernel(),
                home: home,
                fetcherID: fid,
                renew: renew,
                maxAgeSecs: maxAgeSecs,
                lockWaitSecs: lockWaitSecs
            )
            return AccountReading(kernel: result)
        } catch let error as KernelError {
            return AccountReading(error: MonitorError(kernelError: error))
        } catch {
            return AccountReading(error: .unsupported(error.localizedDescription))
        }
    }

    public func finish() {
        lock.lock()
        let fid = fetcherID
        fetcherID = nil
        lock.unlock()
        if let fid {
            try? ClaudockKernel.usageFetcherFinish(fetcherID: fid)
        }
    }
}

// MARK: - Session Analytics

public struct TokenTotals: Codable, Equatable, Sendable {
    public var input: Int64
    public var output: Int64
    public var cacheRead: Int64
    public var cacheWrite: Int64

    public init(input: Int64 = 0, output: Int64 = 0, cacheRead: Int64 = 0, cacheWrite: Int64 = 0) {
        self.input = input
        self.output = output
        self.cacheRead = cacheRead
        self.cacheWrite = cacheWrite
    }

    public var total: Int64 {
        Self.sum(Self.sum(input, output), Self.sum(cacheRead, cacheWrite))
    }

    private static func sum(_ a: Int64, _ b: Int64) -> Int64 {
        let (value, overflow) = a.addingReportingOverflow(b)
        return overflow ? Int64.max : value
    }
}

public struct SessionRecord: Identifiable, Codable, Equatable, Sendable {
    public var id: String { profileCommand + "\u{0}" + filePath }
    public let sessionUUID: String
    public let profileCommand: String
    public let filePath: String
    public let projectPath: String?
    public let title: String
    public let modifiedAt: Date
    public let tokens: TokenTotals
    public let hasUsage: Bool

    public init(
        sessionUUID: String,
        profileCommand: String,
        filePath: String,
        projectPath: String?,
        title: String,
        modifiedAt: Date,
        tokens: TokenTotals,
        hasUsage: Bool
    ) {
        self.sessionUUID = sessionUUID
        self.profileCommand = profileCommand
        self.filePath = filePath
        self.projectPath = projectPath
        self.title = title
        self.modifiedAt = modifiedAt
        self.tokens = tokens
        self.hasUsage = hasUsage
    }
}

public struct DailyTokens: Identifiable, Codable, Equatable, Sendable {
    public var id: Date { day }
    public let day: Date
    public let tokens: Int64

    public init(day: Date, tokens: Int64) {
        self.day = day
        self.tokens = tokens
    }
}

public typealias DailyUsage = DailyTokens

public struct ProfileTokens: Identifiable, Codable, Equatable, Sendable {
    public var id: String { command }
    public let command: String
    public let tokens: TokenTotals
    public let sessions: Int

    public init(command: String, tokens: TokenTotals, sessions: Int) {
        self.command = command
        self.tokens = tokens
        self.sessions = sessions
    }
}

public typealias ProfileUsage = ProfileTokens

public struct AnalyticsSnapshot: Codable, Equatable, Sendable {
    public let sessions: [SessionRecord]
    public let daily: [DailyTokens]
    public let profiles: [ProfileTokens]
    public let totals: TokenTotals
    public let truncated: Bool
    public let scannedFiles: Int
    public let eligibleFiles: Int
    public let scannedBytes: Int64
    public let subagentTokens: TokenTotals

    public init(
        sessions: [SessionRecord],
        daily: [DailyTokens],
        profiles: [ProfileTokens],
        totals: TokenTotals,
        truncated: Bool,
        scannedFiles: Int? = nil,
        eligibleFiles: Int? = nil,
        scannedBytes: Int64 = 0,
        subagentTokens: TokenTotals = TokenTotals()
    ) {
        self.sessions = sessions
        self.daily = daily
        self.profiles = profiles
        self.totals = totals
        self.truncated = truncated
        self.scannedFiles = scannedFiles ?? sessions.count
        self.eligibleFiles = eligibleFiles ?? sessions.count
        self.scannedBytes = scannedBytes
        self.subagentTokens = subagentTokens
    }

    public var hasSharedHistory: Bool {
        profiles.contains { $0.command == SessionAnalytics.sharedProfileCommand }
            || sessions.contains { $0.profileCommand == SessionAnalytics.sharedProfileCommand }
    }
}

public final class SessionAnalyticsCache: @unchecked Sendable {
    public let url: URL?
    public let writeInterval: TimeInterval
    let cacheID = UUID().uuidString
    private let lock = NSLock()
    private var _lastReadBytes: Int64 = 0

    public var lastReadBytes: Int64 {
        lock.lock()
        defer { lock.unlock() }
        return _lastReadBytes
    }

    func setLastReadBytes(_ bytes: Int64) {
        lock.lock()
        _lastReadBytes = bytes
        lock.unlock()
    }

    public init(url: URL?, writeInterval: TimeInterval = 0) {
        self.url = url
        self.writeInterval = writeInterval
    }

    deinit {
        try? ClaudockKernel.analyticsCacheRelease(cacheID: cacheID)
    }

    public static var defaultURL: URL {
        if let path = try? ClaudockKernel.analyticsDefaultCachePath(home: NSHomeDirectory()) {
            return URL(fileURLWithPath: path)
        }
        return URL(fileURLWithPath: NSHomeDirectory())
            .appendingPathComponent("Library/Application Support/Claudock/session-analytics-cache.json")
    }
}

public enum SessionAnalytics {
    public static let sharedProfileCommand = "shared-history"

    public static func scan(
        profiles: [Profile],
        since: Date,
        now: Date = Date(),
        cache: SessionAnalyticsCache? = nil,
        home: String = NSHomeDirectory(),
        tzOffsetSecs: Int32? = nil
    ) -> AnalyticsSnapshot {
        let writeInterval = cache.map { UInt64(max(0, $0.writeInterval.rounded())) } ?? 0
        do {
            let result = try ClaudockKernel.scanAnalytics(
                home: home,
                profiles: profiles.map { $0.toKernel() },
                since: since,
                now: now,
                cacheID: cache?.cacheID,
                cachePath: cache?.url?.path,
                useCache: cache != nil,
                writeIntervalSecs: writeInterval,
                tzOffsetSecs: tzOffsetSecs
            )
            cache?.setLastReadBytes(result.lastReadBytes)
            return result.snapshot
        } catch {
            return AnalyticsSnapshot(
                sessions: [],
                daily: [],
                profiles: [],
                totals: TokenTotals(),
                truncated: true,
                scannedFiles: 0,
                eligibleFiles: 0,
                scannedBytes: 0,
                subagentTokens: TokenTotals()
            )
        }
    }
}
