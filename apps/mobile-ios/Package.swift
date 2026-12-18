// swift-tools-version: 6.0
import PackageDescription

let package = Package(
    name: "AkortMobile",
    defaultLocalization: "en",
    platforms: [
        .iOS(.v18)
    ],
    products: [
        .library(
            name: "AkortApp",
            targets: ["Akort"]
        )
    ],
    targets: [
        .target(
            name: "Akort",
            path: "Akort",
            resources: [
                .process("Localizable.xcstrings"),
                .process("Chat.xcstrings"),
                .process("Inbox.xcstrings")
            ],
            swiftSettings: [
                .enableUpcomingFeature("StrictConcurrency")
            ]
        ),
        .testTarget(
            name: "AkortUITests",
            dependencies: ["Akort"],
            path: "AkortUITests"
        )
    ]
)
