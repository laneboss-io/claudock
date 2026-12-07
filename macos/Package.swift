// swift-tools-version: 6.0
import PackageDescription

let package = Package(
    name: "ClaudockMacOS",
    platforms: [.macOS(.v14)],
    products: [.executable(name: "ClaudockApp", targets: ["ClaudeUsage"])],
    dependencies: [.package(name: "ClaudockCore", path: "../crates/claudock-ffi/swift")],
    targets: [
        .executableTarget(
            name: "ClaudeUsage",
            dependencies: [.product(name: "ClaudockCore", package: "ClaudockCore")]
        ),
        .testTarget(
            name: "ClaudeUsageTests",
            dependencies: [
                "ClaudeUsage",
                .product(name: "ClaudockCore", package: "ClaudockCore"),
            ]
        ),
    ],
    swiftLanguageModes: [.v5]
)
