// swift-tools-version:6.2
// The menu bar item of memopool. It shows what the daemon does and changes its settings.
// The daemon (the Rust binary) does all indexing and search. This app only calls its /status and /settings routes.
import PackageDescription

let package = Package(
    name: "Memopool",
    platforms: [.macOS(.v26)],
    targets: [
        .executableTarget(name: "Memopool", path: "Sources/Memopool", swiftSettings: [.swiftLanguageMode(.v5)]),
    ]
)
