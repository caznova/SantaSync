// swift-tools-version: 6.0
import PackageDescription

let package = Package(
    name: "SsyncMacApp",
    platforms: [.macOS(.v15)],
    products: [
        .executable(name: "SsyncMacApp", targets: ["SsyncMacApp"]),
        .executable(name: "setup-cooldown-probe", targets: ["SetupCooldownProbe"]),
        .executable(name: "ssync-video-thumb", targets: ["SsyncVideoThumb"]),
        .library(name: "SsyncMacCore", targets: ["SsyncMacCore"]),
    ],
    targets: [
        .target(
            name: "SsyncMacCore",
            // Security, LocalAuthentication and ServiceManagement are linked only where a source file
            // imports them, so the credential-free Queue UI fixture build links none of the three.
            linkerSettings: [
                .linkedFramework("AppKit"),
                .linkedFramework("CoreGraphics"),
            ]
        ),
        .executableTarget(
            name: "SetupCooldownProbe",
            dependencies: ["SsyncMacCore"]
        ),
        .executableTarget(
            name: "SsyncVideoThumb",
            linkerSettings: [
                .linkedFramework("AVFoundation"),
                .linkedFramework("CoreGraphics"),
                .linkedFramework("CoreMedia"),
                .linkedFramework("ImageIO"),
            ]
        ),
        .executableTarget(
            name: "SsyncMacApp",
            dependencies: ["SsyncMacCore"],
            linkerSettings: [
                .linkedFramework("AVFoundation"),
                .linkedFramework("AVKit"),
                .linkedFramework("PDFKit"),
            ]
        ),
        .testTarget(
            name: "SsyncMacAppTests",
            dependencies: ["SsyncMacApp"]
        ),
        .testTarget(
            name: "SsyncMacCoreTests",
            dependencies: ["SsyncMacCore"]
        ),
    ],
    swiftLanguageModes: [.v6]
)
