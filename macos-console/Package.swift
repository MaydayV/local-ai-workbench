// swift-tools-version: 5.10
import PackageDescription

let package = Package(
    name: "LocalAIWorkbench",
    platforms: [
        .macOS(.v14)
    ],
    products: [
        .library(
            name: "WorkbenchBridge",
            targets: ["WorkbenchBridge"]
        ),
        .executable(
            name: "workbench-helper",
            targets: ["WorkbenchHelper"]
        ),
        .executable(
            name: "LocalAIWorkbenchApp",
            targets: ["LocalAIWorkbenchApp"]
        )
    ],
    targets: [
        .target(
            name: "WorkbenchBridge",
            path: "Sources/WorkbenchBridge",
            linkerSettings: [
                .linkedLibrary("sqlite3")
            ]
        ),
        .executableTarget(
            name: "WorkbenchHelper",
            dependencies: ["WorkbenchBridge"],
            path: "Sources/WorkbenchHelper"
        ),
        .executableTarget(
            name: "LocalAIWorkbenchApp",
            dependencies: ["WorkbenchBridge"],
            path: "Sources/LocalAIWorkbenchApp"
        ),
        .testTarget(
            name: "WorkbenchBridgeTests",
            dependencies: ["WorkbenchBridge"],
            path: "Tests/WorkbenchBridgeTests",
            linkerSettings: [
                .linkedLibrary("sqlite3")
            ]
        )
    ]
)
