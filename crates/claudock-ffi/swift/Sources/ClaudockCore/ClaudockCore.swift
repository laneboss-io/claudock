import ClaudockCoreFFI
import Foundation

public struct KernelError: Error, LocalizedError, Equatable, Decodable, Sendable {
    public let code: String
    public let message: String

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
}

public struct KernelVertex: Codable, Equatable, Sendable {
    public let project: String
    public let region: String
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
        let ptr = home.withCString { homePtr in
            claudock_list_profiles_json(homePtr)
        }
        return try decodeEnvelope(ptr)
    }

    public static func readUsageCache(home: String, now: Date = Date()) throws -> KernelUsageCache {
        let ms = Int64((now.timeIntervalSince1970 * 1000.0).rounded())
        let ptr = home.withCString { homePtr in
            claudock_read_usage_cache_json(homePtr, ms)
        }
        return try decodeEnvelope(ptr)
    }

    public static func fetchUsagePass(_ request: KernelFetchRequest) throws -> KernelFetchPassResult {
        let encoded = try JSONEncoder().encode(request)
        guard let requestJSON = String(data: encoded, encoding: .utf8) else {
            throw KernelError(code: "invalid_json", message: "could not encode request")
        }
        let ptr = requestJSON.withCString { reqPtr in
            claudock_fetch_usage_pass_json(reqPtr)
        }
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
