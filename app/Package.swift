// swift-tools-version:5.9
import PackageDescription

// Language mode 5 on purpose: the release runner has an older Xcode than a developer Mac.
let package = Package(
    name: "ntfs-ai-app",
    platforms: [.macOS(.v13)],
    products: [
        .library(name: "NtfsAIKit", targets: ["NtfsAIKit"]),
        .executable(name: "ntfs-ai-app", targets: ["ntfs-ai-app"]),
    ],
    targets: [
        .target(name: "NtfsAIKit"),
        .executableTarget(name: "ntfs-ai-app", dependencies: ["NtfsAIKit"]),
        .testTarget(name: "NtfsAIKitTests", dependencies: ["NtfsAIKit"]),
    ],
    swiftLanguageVersions: [.v5]
)
