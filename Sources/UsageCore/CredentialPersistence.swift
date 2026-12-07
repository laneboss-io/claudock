import Foundation
import Darwin
import Security

enum CredentialSource: Equatable, Sendable {
    case keychain(service: String)
    case file(path: String, device: UInt64, inode: UInt64)
}

struct StoredCredentials: @unchecked Sendable {
    let profile: Profile
    let data: Data
    let source: CredentialSource
    var credentials: Credentials { get throws { try Credentials.parse(data) } }
}

private let keychainInteractionLock = NSLock()
private let credentialSizeLimit = 1_048_576
private let securityStdinCommandLimit = 4_032
private let keychainCredentialSizeLimit = 131_072

enum SecurityWritePlan: Equatable, Sendable {
    /// Tier 1: `security -i` with `-X "<hex>"` on stdin (zero argv exposure, arbitrary bytes).
    case stdinHex(Data)
    /// Tier 2: `security -i` with `-w "<escaped>"` on stdin (zero argv exposure, printable ASCII 0x20...0x7E).
    case stdinPlain(Data)
    /// Tier 3: `/usr/bin/security add-generic-password -U ... -X <hex>` via argv (matches Claude Code 2.1.337 fallback).
    case argvHex([String])
}

extension CredentialStore {
    static func readStored(profile: Profile) throws -> StoredCredentials {
        try readStored(profile: profile, securityRead: runSecurity)
    }

    /// Reads the item of another account or keychain file, so tests exercise the production path
    /// against a temporary keychain instead of the user's login Keychain.
    static func readStored(profile: Profile, account: String, keychainPath: String?) throws -> StoredCredentials {
        try readStored(profile: profile, securityRead: {
            try runSecurity(service: $0, timeout: 15, account: account, keychainPath: keychainPath)
        })
    }

    /// Reads one exact backend. A locked or malformed Keychain item never selects plaintext.
    /// The injectable boundary keeps tests away from the user's Keychain.
    static func readStored(profile: Profile,
                           securityRead: (String) throws -> (data: Data, status: Int32)) throws -> StoredCredentials {
        guard profile.configDirectory.hasPrefix("/"), !profile.configDirectory.utf8.contains(0) else { throw MonitorError.noCredentials }
        let service = serviceName(for: profile)
        let result = try securityRead(service)
        if result.status == 0 {
            return StoredCredentials(profile: profile, data: try decodeStoredJSON(result.data), source: .keychain(service: service))
        }
        guard result.status == 44 else { throw MonitorError.keychainLocked }
        let path = URL(fileURLWithPath: profile.configDirectory).appendingPathComponent(".credentials.json").path
        do {
            return try withCredentialParent(path) { parent, _, _ in
                let read = try readCredentialFile(parent: parent, name: ".credentials.json")
                _ = try Credentials.parse(read.data)
                return StoredCredentials(profile: profile, data: read.data,
                                         source: .file(path: path, device: fileDevice(read.info), inode: read.info.st_ino))
            }
        } catch { throw MonitorError.noCredentials }
    }

    /// The caller must hold Claude's shared storage-write lock. Passing the original data
    /// checks write access without changing credential content or replacing the file inode.
    static func writeStored(_ data: Data, replacing record: StoredCredentials,
                            account: String = NSUserName(), keychainPath: String? = nil) throws {
        guard data.count <= credentialSizeLimit, (try? Credentials.parse(data)) != nil else { throw MonitorError.credentialWriteFailed }
        switch record.source {
        case .keychain(let service):
            guard service == serviceName(for: record.profile) else { throw MonitorError.credentialChanged }
            try updateExistingKeychain(data, record: record, service: service, account: account, keychainPath: keychainPath)
        case .file(let path, let device, let inode):
            let expected = URL(fileURLWithPath: record.profile.configDirectory).appendingPathComponent(".credentials.json").path
            guard path == expected else { throw MonitorError.credentialChanged }
            try updateExistingFile(data, record: record, path: path, device: device, inode: inode)
        }
    }

    static func decodeStoredJSON(_ data: Data) throws -> Data {
        guard data.count <= credentialSizeLimit * 2 + 2 else { throw MonitorError.noCredentials }
        let plaintext = data.last == 0x0A ? Data(data.dropLast()) : data
        if plaintext.count <= credentialSizeLimit, (try? Credentials.parse(plaintext)) != nil {
            // security prints one terminating newline after a plaintext password value.
            // Strip that terminator only; preserve any whitespace belonging to the value.
            return plaintext
        }
        // `security -w` can return non-ASCII JSON as hex. Decode only a complete,
        // nonempty ASCII hex value; no partial decoding or lossy string conversion.
        guard let string = String(data: data, encoding: .utf8) else { throw MonitorError.noCredentials }
        let hex = string.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !hex.isEmpty, hex.utf8.count <= credentialSizeLimit * 2, hex.utf8.count % 2 == 0,
              hex.utf8.allSatisfy({ (48...57).contains($0) || (65...70).contains($0) || (97...102).contains($0) }) else { throw MonitorError.noCredentials }
        var decoded = Data(capacity: hex.utf8.count / 2)
        var offset = hex.startIndex
        while offset < hex.endIndex {
            let end = hex.index(offset, offsetBy: 2)
            guard let byte = UInt8(hex[offset..<end], radix: 16) else { throw MonitorError.noCredentials }
            decoded.append(byte); offset = end
        }
        _ = try Credentials.parse(decoded)
        return decoded
    }

    private static let hexDigits: [UInt8] = Array("0123456789abcdef".utf8)

    private static func hexEncode(_ data: Data) -> String {
        var bytes = [UInt8]()
        bytes.reserveCapacity(data.count * 2)
        for byte in data {
            bytes.append(hexDigits[Int(byte >> 4)])
            bytes.append(hexDigits[Int(byte & 0x0F)])
        }
        return String(decoding: bytes, as: UTF8.self)
    }

    private static func escapeSecurityPlaintext(_ data: Data, maxLength: Int) -> [UInt8]? {
        guard maxLength >= data.count else { return nil }
        var escaped = [UInt8]()
        escaped.reserveCapacity(min(maxLength, data.count + 64))
        for byte in data {
            guard (0x20...0x7E).contains(byte) else { return nil }
            if byte == 0x5C || byte == 0x22 { escaped.append(0x5C) }
            escaped.append(byte)
            if escaped.count > maxLength { return nil }
        }
        return escaped
    }

    private static func isValidKeychainPath(_ path: String) -> Bool {
        guard path.hasPrefix("/") else { return false }
        return !path.utf8.contains(where: { $0 < 0x20 || $0 == 0x7F || $0 == 0x22 || $0 == 0x5C })
    }

    private static func validateKeychainSelectors(account: String, service: String, keychainPath: String?) throws {
        let allowedAccount = #"\A[a-zA-Z0-9._-]+\z"#
        let allowedService = #"\AClaude Code-credentials(?:-[a-f0-9]{8})?\z"#
        guard account.range(of: allowedAccount, options: .regularExpression) != nil,
              service.range(of: allowedService, options: .regularExpression) != nil,
              !account.utf8.contains(10), !account.utf8.contains(13),
              !service.utf8.contains(10), !service.utf8.contains(13),
              !account.utf8.contains(0), !service.utf8.contains(0),
              keychainPath.map(isValidKeychainPath) ?? true else {
            throw MonitorError.credentialWriteFailed
        }
    }

    /// Selects the `/usr/bin/security` write tier for a Keychain credential payload so every write
    /// executes as `/usr/bin/security` and preserves the `apple-tool:` XARA partition ID:
    /// 1. `security -i` with `-X "<hex>"` when total command UTF-8 bytes `<= 4,032` (stdin only).
    /// 2. `security -i` with `-w "<escaped>"` when payload is printable ASCII (`0x20...0x7E`) and
    ///    total command UTF-8 bytes `<= 4,032` (stdin only).
    /// 3. Direct `/usr/bin/security add-generic-password -U ... -X <hex>` up to 128 KiB (matches Claude Code 2.1.337).
    static func securityWritePlan(_ data: Data, account: String, service: String,
                                  keychainPath: String? = nil) throws -> SecurityWritePlan {
        try validateKeychainSelectors(account: account, service: service, keychainPath: keychainPath)
        guard data.count <= keychainCredentialSizeLimit else { throw MonitorError.credentialWriteFailed }

        let keychainSuffix = keychainPath.map { " \"\($0)\"" } ?? ""
        let stdinSuffix = "\"\(keychainSuffix)\n"

        // Tier 1: `security -i` with `-X "<hex>"`
        let hexPrefix = "add-generic-password -U -a \"\(account)\" -s \"\(service)\" -X \""
        if hexPrefix.utf8.count + data.count * 2 + stdinSuffix.utf8.count <= securityStdinCommandLimit {
            return .stdinHex(Data((hexPrefix + hexEncode(data) + stdinSuffix).utf8))
        }

        // Tier 2: `security -i` with `-w "<escaped>"` for printable ASCII 0x20...0x7E
        let plainPrefix = "add-generic-password -U -a \"\(account)\" -s \"\(service)\" -w \""
        let maxEscapedBytes = securityStdinCommandLimit - plainPrefix.utf8.count - stdinSuffix.utf8.count
        if maxEscapedBytes >= data.count, let escaped = escapeSecurityPlaintext(data, maxLength: maxEscapedBytes) {
            var command = Data()
            command.reserveCapacity(plainPrefix.utf8.count + escaped.count + stdinSuffix.utf8.count)
            command.append(contentsOf: plainPrefix.utf8)
            command.append(contentsOf: escaped)
            command.append(contentsOf: stdinSuffix.utf8)
            return .stdinPlain(command)
        }

        // Tier 3: `/usr/bin/security add-generic-password -U -a <account> -s <service> -X <hex> [keychainPath]`
        var arguments = ["add-generic-password", "-U", "-a", account, "-s", service, "-X", hexEncode(data)]
        if let keychainPath { arguments.append(keychainPath) }
        return .argvHex(arguments)
    }

    /// Runs `/usr/bin/security` directly with explicit arguments and a 2-second timeout.
    private static func runSecurityWriteArguments(_ arguments: [String]) -> Bool {
        let process = Process()
        process.executableURL = URL(fileURLWithPath: "/usr/bin/security")
        process.arguments = arguments
        process.standardInput = FileHandle.nullDevice
        process.standardOutput = FileHandle.nullDevice
        process.standardError = FileHandle.nullDevice
        let deadline = DispatchWorkItem { if process.isRunning { process.terminate() } }
        do { try process.run() } catch { return false }
        DispatchQueue.global().asyncAfter(deadline: .now() + 2, execute: deadline)
        process.waitUntilExit()
        deadline.cancel()
        return process.terminationReason == .exit && process.terminationStatus == 0
    }

    /// Replaces the value of the one existing item through `/usr/bin/security` so macOS preserves the
    /// `apple-tool:` XARA partition ID (direct `SecItemUpdate` from ClaudockApp would overwrite it to
    /// ClaudockApp's code identity and cause Keychain prompts for Claude Code and `security`).
    /// `account` and `keychainPath` default to the signed-in user and the default search list;
    /// tests pass a temporary keychain file.
    static func updateExistingKeychain(_ data: Data, record: StoredCredentials, service: String,
                                       account: String = NSUserName(), keychainPath: String? = nil) throws {
        let plan = try securityWritePlan(data, account: account, service: service, keychainPath: keychainPath)
        try requireUnlockedKeychain(at: keychainPath)
        let identity = try existingKeychainIdentity(service: service, account: account, keychainPath: keychainPath)
        let current = try rereadKeychainForWrite(service: service, account: account, keychainPath: keychainPath)
        guard sameCredentialJSON(current, record.data),
              try existingKeychainIdentity(service: service, account: account, keychainPath: keychainPath) == identity else { throw MonitorError.credentialChanged }
        // security -U has an upsert primitive. Claude's shared storage lock plus these
        // before/after guards coordinate normal writers; this is not an unconditional
        // no-recreation guarantee against another process bypassing that lock.
        switch plan {
        case .stdinHex(let command), .stdinPlain(let command):
            guard runSecurityCommand(command) else { throw MonitorError.credentialWriteFailed }
        case .argvHex(let arguments):
            guard runSecurityWriteArguments(arguments) else { throw MonitorError.credentialWriteFailed }
        }
        guard try existingKeychainIdentity(service: service, account: account, keychainPath: keychainPath) == identity else { throw MonitorError.credentialChanged }
        let saved = try rereadKeychainForWrite(service: service, account: account, keychainPath: keychainPath)
        guard saved == data, try existingKeychainIdentity(service: service, account: account, keychainPath: keychainPath) == identity else { throw MonitorError.credentialChanged }
        // If identity changed, preserve the replacement. It cannot be attributed safely
        // to this command, even when it happens to contain the bytes we attempted to save.
    }

    private static func rereadKeychainForWrite(service: String, account: String, keychainPath: String?) throws -> Data {
        let result = try runSecurity(service: service, timeout: 2, account: account, keychainPath: keychainPath)
        if result.status == 44 { throw MonitorError.credentialChanged }
        guard result.status == 0 else { throw MonitorError.credentialWriteFailed }
        do { return try decodeStoredJSON(result.data) }
        catch { throw MonitorError.credentialChanged }
    }

    private static func sameCredentialJSON(_ first: Data, _ second: Data) -> Bool {
        guard let firstJSON = try? JSONSerialization.jsonObject(with: first),
              let secondJSON = try? JSONSerialization.jsonObject(with: second),
              let firstCanonical = try? JSONSerialization.data(withJSONObject: firstJSON, options: [.sortedKeys]),
              let secondCanonical = try? JSONSerialization.data(withJSONObject: secondJSON, options: [.sortedKeys]) else { return false }
        return firstCanonical == secondCanonical
    }

    /// `security -w` waits on an unlock dialog when its keychain is locked, so check the lock state first
    /// and fail at once. `path` names a test's keychain file; nil means the default keychain.
    private static func requireUnlockedKeychain(at path: String?) throws {
        let keychain = try openKeychain(at: path)
        var status: SecKeychainStatus = 0
        guard SecKeychainGetStatus(keychain, &status) == errSecSuccess,
              status & SecKeychainStatus(kSecUnlockStateStatus) != 0 else { throw MonitorError.credentialWriteFailed }
    }

    /// The keychain file a test passes in, or nil for the default search list.
    private static func openKeychain(at path: String?) throws -> SecKeychain? {
        guard let path else { return nil }
        var keychain: SecKeychain?
        guard path.withCString({ SecKeychainOpen($0, &keychain) }) == errSecSuccess, keychain != nil else {
            throw MonitorError.credentialWriteFailed
        }
        return keychain
    }

    /// The persistent reference of the existing item. A missing item is `.credentialChanged`, never created.
    static func existingKeychainIdentity(service: String, account: String = NSUserName(), keychainPath: String? = nil) throws -> Data {
        try validateKeychainSelectors(account: account, service: service, keychainPath: keychainPath)
        // Reference-only lookup avoids secret-read ACL prompts. Serialize and restore legacy
        // Keychain's process-wide interaction setting around the native query.
        return try withKeychainInteractionDisabled {
            var query: [String: Any] = [kSecClass as String: kSecClassGenericPassword,
                                       kSecAttrService as String: service, kSecAttrAccount as String: account,
                                       kSecMatchLimit as String: kSecMatchLimitOne,
                                       kSecReturnPersistentRef as String: true,
                                       kSecUseAuthenticationUI as String: kSecUseAuthenticationUIFail]
            if let keychain = try openKeychain(at: keychainPath) { query[kSecMatchSearchList as String] = [keychain] }
            var result: CFTypeRef?
            let status = SecItemCopyMatching(query as CFDictionary, &result)
            if status == errSecItemNotFound { throw MonitorError.credentialChanged }
            guard status == errSecSuccess, let identity = result as? Data, !identity.isEmpty else {
                throw MonitorError.credentialWriteFailed
            }
            return identity
        }
    }

    private static func withKeychainInteractionDisabled<T>(_ operation: () throws -> T) throws -> T {
        keychainInteractionLock.lock()
        defer { keychainInteractionLock.unlock() }
        var allowed: DarwinBoolean = false
        guard SecKeychainGetUserInteractionAllowed(&allowed) == errSecSuccess else {
            throw MonitorError.credentialWriteFailed
        }
        defer { _ = SecKeychainSetUserInteractionAllowed(allowed.boolValue) }
        guard SecKeychainSetUserInteractionAllowed(false) == errSecSuccess else {
            throw MonitorError.credentialWriteFailed
        }
        return try operation()
    }

    private static func updateExistingFile(_ data: Data, record: StoredCredentials, path: String, device: UInt64, inode: UInt64) throws {
        try withCredentialParent(path) { parent, parentPath, parentInfo in
            let name = ".credentials.json"
            func validateCurrent() throws {
                try validateCredentialParent(parentPath, expected: parentInfo)
                let current = try readCredentialFile(parent: parent, name: name)
                guard fileDevice(current.info) == device, current.info.st_ino == inode, current.data == record.data else { throw MonitorError.credentialChanged }
            }
            try validateCurrent()
            let temporary = ".claudock-credentials-\(UUID().uuidString).tmp"
            let fd = openat(parent, temporary, O_WRONLY | O_CREAT | O_EXCL | O_NOFOLLOW | O_CLOEXEC, 0o600)
            guard fd >= 0 else { throw MonitorError.credentialWriteFailed }
            var removeTemporary = true
            defer { close(fd); if removeTemporary { unlinkat(parent, temporary, 0) } }
            guard fchmod(fd, 0o600) == 0 else { throw MonitorError.credentialWriteFailed }
            try data.withUnsafeBytes { bytes in
                var written = 0
                while written < bytes.count {
                    let count = Darwin.write(fd, bytes.baseAddress!.advanced(by: written), bytes.count - written)
                    if count < 0 && errno == EINTR { continue }
                    guard count > 0 else { throw MonitorError.credentialWriteFailed }
                    written += count
                }
            }
            guard fsync(fd) == 0 else { throw MonitorError.credentialWriteFailed }
            try validateCurrent()
            if data == record.data { return }
            // SWAP requires both paths to exist. A concurrent deletion cannot be turned
            // into a newly-created credential file, as an ordinary rename could do.
            guard renameatx_np(parent, temporary, parent, name, UInt32(RENAME_SWAP)) == 0 else {
                throw errno == ENOENT ? MonitorError.credentialChanged : MonitorError.credentialWriteFailed
            }
            // After exchange this name contains the displaced file, not our temporary.
            // Preserve it unless its identity/content is verified or a rollback succeeds.
            removeTemporary = false
            let displaced = try readCredentialFile(parent: parent, name: temporary)
            if fileDevice(displaced.info) != device || displaced.info.st_ino != inode || displaced.data != record.data {
                // Do not delete unexpected data from a writer that bypassed Claude's lock.
                // Restore it only while the destination still names our replacement inode.
                var ownInfo = stat(), destinationInfo = stat()
                if fstat(fd, &ownInfo) == 0,
                   fstatat(parent, name, &destinationInfo, AT_SYMLINK_NOFOLLOW) == 0,
                   ownInfo.st_ino == destinationInfo.st_ino, ownInfo.st_dev == destinationInfo.st_dev,
                   renameatx_np(parent, temporary, parent, name, UInt32(RENAME_SWAP)) == 0 {
                    removeTemporary = true
                    throw MonitorError.credentialChanged
                }
                throw MonitorError.credentialChanged
            }
            removeTemporary = true
            try validateCredentialParent(parentPath, expected: parentInfo)
            guard fsync(parent) == 0 else { throw MonitorError.credentialWriteFailed }
        }
    }
}

private func fileDevice(_ info: stat) -> UInt64 { UInt64(UInt32(bitPattern: info.st_dev)) }

private func withCredentialParent<T>(_ path: String, _ action: (Int32, String, stat) throws -> T) throws -> T {
    guard path.hasPrefix("/"), !path.utf8.contains(0) else { throw MonitorError.credentialChanged }
    let parentPath = URL(fileURLWithPath: path).deletingLastPathComponent().path
    guard let canonical = realpath(parentPath, nil) else { throw MonitorError.credentialChanged }
    defer { free(canonical) }
    let parent = open(canonical, O_RDONLY | O_DIRECTORY | O_NOFOLLOW | O_CLOEXEC)
    guard parent >= 0 else { throw MonitorError.credentialWriteFailed }
    defer { close(parent) }
    var info = stat()
    guard fstat(parent, &info) == 0, info.st_mode & mode_t(S_IFMT) == mode_t(S_IFDIR),
          info.st_uid == geteuid(), info.st_mode & 0o022 == 0 else { throw MonitorError.credentialWriteFailed }
    try validateCredentialParent(parentPath, expected: info)
    return try action(parent, parentPath, info)
}

private func validateCredentialParent(_ path: String, expected: stat) throws {
    var current = stat()
    guard stat(path, &current) == 0, current.st_dev == expected.st_dev, current.st_ino == expected.st_ino,
          current.st_uid == geteuid(), current.st_mode & mode_t(S_IFMT) == mode_t(S_IFDIR),
          current.st_mode & 0o022 == 0 else { throw MonitorError.credentialChanged }
}

private func readCredentialFile(parent: Int32, name: String) throws -> (data: Data, info: stat) {
    let fd = openat(parent, name, O_RDONLY | O_NOFOLLOW | O_NONBLOCK | O_CLOEXEC)
    guard fd >= 0 else { throw MonitorError.credentialChanged }
    defer { close(fd) }
    var before = stat()
    guard fstat(fd, &before) == 0, before.st_mode & mode_t(S_IFMT) == mode_t(S_IFREG),
          before.st_uid == geteuid(), before.st_nlink == 1,
          before.st_size >= 0, before.st_size <= credentialSizeLimit else { throw MonitorError.credentialChanged }
    var data = Data(), buffer = [UInt8](repeating: 0, count: 16_384)
    while true {
        let count = Darwin.read(fd, &buffer, buffer.count)
        if count < 0 && errno == EINTR { continue }
        guard count >= 0 else { throw MonitorError.credentialWriteFailed }
        if count == 0 { break }
        guard data.count + count <= credentialSizeLimit else { throw MonitorError.credentialChanged }
        data.append(contentsOf: buffer.prefix(count))
    }
    var after = stat(), linked = stat()
    guard fstat(fd, &after) == 0, fstatat(parent, name, &linked, AT_SYMLINK_NOFOLLOW) == 0,
          after.st_ino == before.st_ino, after.st_dev == before.st_dev, after.st_size == before.st_size,
          after.st_mtimespec.tv_sec == before.st_mtimespec.tv_sec, after.st_mtimespec.tv_nsec == before.st_mtimespec.tv_nsec,
          linked.st_ino == before.st_ino, linked.st_dev == before.st_dev, linked.st_nlink == 1,
          data.count == before.st_size else { throw MonitorError.credentialChanged }
    return (data, after)
}
