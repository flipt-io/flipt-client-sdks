// swift-tools-version: 5.9

import PackageDescription

let package = Package(
    name: "flipt_client",
    platforms: [
        .iOS("12.0"),
    ],
    products: [
        .library(name: "flipt-client", type: .dynamic, targets: ["flipt_client"])
    ],
    dependencies: [
        .package(name: "FlutterFramework", path: "../FlutterFramework")
    ],
    targets: [
        .binaryTarget(
            name: "FliptEngineFFI",
            path: "FliptEngineFFI.xcframework"
        ),
        .target(
            name: "flipt_client",
            dependencies: [
                "FliptEngineFFI",
                .product(name: "FlutterFramework", package: "FlutterFramework")
            ],
            cSettings: [
                .headerSearchPath("include/flipt_client")
            ]
        )
    ]
)
