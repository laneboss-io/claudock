// swift-tools-version: 6.0
import Foundation
import PackageDescription

let packageDir = URL(fileURLWithPath: #filePath).deletingLastPathComponent()
let env = ProcessInfo.processInfo.environment
let releaseLibDir: String = {
    if let explicit = env["CLAUDOCK_FFI_LIB_DIR"], !explicit.isEmpty {
        return URL(fileURLWithPath: explicit).standardizedFileURL.path
    }
    if let cargoTarget = env["CARGO_TARGET_DIR"], !cargoTarget.isEmpty {
        return URL(fileURLWithPath: cargoTarget)
            .appendingPathComponent("release")
            .standardizedFileURL.path
    }
    return packageDir
        .appendingPathComponent("../../../target/release")
        .standardizedFileURL.path
}()

let package = Package(
    name: "ClaudockCore",
    platforms: [.macOS(.v14)],
    products: [
        .library(name: "ClaudockCore", targets: ["ClaudockCore"]),
    ],
    targets: [
        .target(
            name: "ClaudockCoreFFI",
            path: "Sources/ClaudockCoreFFI",
            publicHeadersPath: "include"
        ),
        .target(
            name: "ClaudockCore",
            dependencies: ["ClaudockCoreFFI"],
            path: "Sources/ClaudockCore",
            linkerSettings: [
                .unsafeFlags(["-L\(releaseLibDir)", "-lclaudock_ffi"]),
                .linkedFramework("Security"),
                .linkedFramework("CoreFoundation"),
                .linkedFramework("SystemConfiguration"),
                .linkedLibrary("System"),
            ]
        ),
        .testTarget(
            name: "ClaudockCoreTests",
            dependencies: ["ClaudockCore"],
            path: "Tests/ClaudockCoreTests"
        ),
    ],
    swiftLanguageModes: [.v5]
)
