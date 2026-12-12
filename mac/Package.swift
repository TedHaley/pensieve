// swift-tools-version:6.2
// The menu bar item of pond.wiki. It shows what the daemon does and changes its settings.
// The daemon (the Rust binary) does all indexing and search. This app only calls its /status and /settings routes.
import PackageDescription

let package = Package(
    name: "Pond",
    platforms: [.macOS(.v14)],
    targets: [
        .executableTarget(name: "Pond", path: "Sources/Pond", swiftSettings: [.swiftLanguageMode(.v5)]),
    ]
)
