// swift-tools-version: 6.2

import PackageDescription

let package = Package(
    name: "MessageClientCore",
    platforms: [
        .iOS(.v17),
        .macOS(.v14),
    ],
    products: [
        .library(name: "MessageClientCore", targets: ["MessageClientCore"]),
    ],
    targets: [
        .target(
            name: "MessageClientCore",
            linkerSettings: [.linkedLibrary("sqlite3")]
        ),
        .testTarget(
            name: "MessageClientCoreTests",
            dependencies: ["MessageClientCore"]
        ),
    ]
)
