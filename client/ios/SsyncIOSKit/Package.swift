// swift-tools-version: 6.0
import PackageDescription

let package = Package(
    name: "SsyncIOSKit",
    platforms: [.iOS(.v17), .macOS(.v15)],
    products: [
        .library(name: "SsyncBindings", targets: ["SsyncBindings"]),
        .library(name: "SsyncIOSCore", targets: ["SsyncIOSCore"]),
        .library(name: "SsyncIOSFileProvider", targets: ["SsyncIOSFileProvider"]),
    ],
    targets: [
        .binaryTarget(name: "SsyncIOSFFI", path: "../build/SsyncIOSFFI.xcframework"),
        .target(name: "SsyncBindings", dependencies: ["SsyncIOSFFI"],
                swiftSettings: [.swiftLanguageMode(.v5)],
                linkerSettings: [.linkedFramework("Security"), .linkedFramework("Foundation")]),
        .target(name: "SsyncIOSCore", dependencies: ["SsyncBindings"],
                swiftSettings: [.swiftLanguageMode(.v6)],
                linkerSettings: [.linkedFramework("Security"), .linkedFramework("LocalAuthentication"),
                                 .linkedFramework("AVFoundation"), .linkedFramework("PDFKit")]),
        .target(name: "SsyncIOSFileProvider", dependencies: ["SsyncIOSCore"],
                swiftSettings: [.swiftLanguageMode(.v6)],
                linkerSettings: [.linkedFramework("FileProvider"), .linkedFramework("UniformTypeIdentifiers")]),
        .target(name: "SsyncIOSFake", dependencies: ["SsyncIOSCore"],
                swiftSettings: [.swiftLanguageMode(.v6)]),
        .testTarget(name: "SsyncBindingsSmokeTests", dependencies: ["SsyncBindings", "SsyncIOSCore"],
                    swiftSettings: [.swiftLanguageMode(.v6)]),
        .executableTarget(name: "SsyncRecoveryProbe", dependencies: ["SsyncIOSCore"]),
        .testTarget(name: "SsyncIOSCoreTests", dependencies: ["SsyncBindings", "SsyncIOSCore", "SsyncIOSFileProvider", "SsyncIOSFake", "SsyncRecoveryProbe"],
                    resources: [.copy("MediaFixtures"), .copy("FixtureRelay.py")],
                    swiftSettings: [.swiftLanguageMode(.v6)]),
    ]
)
