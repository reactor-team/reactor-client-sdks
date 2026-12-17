// swift-tools-version: 6.0
//
// The Swift SDK's manifest, at the repository root because SwiftPM requires it
// there: a package living in a subdirectory cannot be resolved as a git
// dependency, and `.package(url:)` has no notion of a path inside the repo.
// Everything the manifest points at lives under `sdks/swift/`, beside the other
// bindings — only this file has to sit up here.
//
// Consumers therefore depend on the repository itself:
//
//     .package(url: "https://github.com/reactor-team/reactor-client-sdks", from: "1.0.0")
//
// which is also why Swift releases are tagged `v<version>` rather than
// `swift-v<version>`: SwiftPM only recognises `1.0.0` and `v1.0.0`. See
// CONTRIBUTING.md, where that exception is written down beside `python-v*`.

import PackageDescription

// ── Where libreactor_ffi comes from ──────────────────────────────────────────
//
// Three answers, and all three are called `CReactorFFI`: that is the module
// `import CReactorFFI` resolves, and the name the XCFramework's own module map
// declares. The SDK's own code cannot tell which one it got, which is the point —
// what the development loop tests is what ships.
//
//   REACTOR_XCFRAMEWORK=<path>   a binary target over an archive already on disk.
//                                SwiftPM requires that path to be relative to the
//                                package root, which `target/xcframework/` — where
//                                build:xcframework puts it — already is.
//   REACTOR_SWIFT_DEV=1          the crate's header, with the library linked from
//                                a cargo build by scripts/swift.sh. The inner
//                                loop: waiting for six Rust targets before every
//                                `swift test` is not a loop anyone would use.
//   neither                      the XCFramework a release publishes, which is
//                                the only shape that works for an app — there is
//                                no source distribution, because building the
//                                native library needs a Rust toolchain and a
//                                libwebrtc download.
//
// That last one is `releasedFFI` below: the URL and checksum of the archive the
// last release published. release-swift.yml commits them on each release's own
// pull request, because the checksum of an archive has to be committed alongside
// the version that produces it. So with neither variable set, a bare
// `swift build` and Xcode opening this package download and link that release's
// binary, not a build of this checkout; REACTOR_SWIFT_DEV=1, which
// scripts/swift.sh sets, links a cargo build instead. Were `releasedFFI` `nil`,
// the package would fall back to that development shape rather than fail.
//
// A real URL plus a real sha256 checksum cannot fit `.swift-format`'s
// 100-column limit on one line, and neither token can be wrapped without
// changing its value — so the directive below has to stay even after
// release-swift.yml fills this in, not just while it reads `nil`.
// swift-format-ignore
let releasedFFI: (url: String, checksum: String)? = (url: "https://github.com/reactor-team/reactor-client-sdks/releases/download/v1.8.0/ReactorFFI.xcframework.zip", checksum: "a8f8e61154f75e040be1b8147f8c756d2c4eaaf358b50562741c404206d0b07d")

let ffiTarget: Target = {
    if let archive = Context.environment["REACTOR_XCFRAMEWORK"] {
        return .binaryTarget(name: "CReactorFFI", path: archive)
    }
    if let released = releasedFFI, Context.environment["REACTOR_SWIFT_DEV"] == nil {
        return .binaryTarget(name: "CReactorFFI", url: released.url, checksum: released.checksum)
    }
    return .systemLibrary(name: "CReactorFFI", path: "sdks/swift/Sources/CReactorFFI")
}()

let package = Package(
    name: "reactor-sdk",
    // macOS 13 and iOS 16 — what the shipped binary actually requires, not the
    // lowest floor any one slice could hold.
    //
    // reactor-webrtc's prebuilt libwebrtc goes down to macOS 11 on arm64, but
    // its x86_64 build is made for 13, and the XCFramework's macOS slice is a
    // single lipo'd arm64 + x86_64 archive. So 13 is the floor for both
    // architectures, and saying 11 here would let SwiftPM resolve this package
    // for an app targeting macOS 11 that then fails against a binary needing 13.
    //
    // Intel Macs are why this is 13 rather than 11: an arm64-only slice could
    // hold the lower floor, at the price of every x86_64 Mac. That trade is
    // decided here in favour of Intel. (The Intel *simulator* is a different
    // question and is genuinely unsupported — see rust-toolchain.toml.) The
    // platform table in sdks/swift/README.md is the full story.
    //
    // tvOS 17, one above iOS's twin, because of libwebrtc: its audio device
    // uses AVAudioSession and voice-processing APIs that tvOS gained in 17, so
    // reactor-webrtc builds its tvOS archive for 17.0 and nothing linked against
    // it can go lower. tvOS 17 runs on every Apple TV that tvOS 16 does, so the
    // extra version costs no hardware. (The Swift sources alone compile at 16:
    // `Camera` and `Microphone`, whose capture classes arrived in 17, are
    // unavailable on tvOS.)
    //
    // The XCFramework has a tvOS device slice and a tvOS simulator slice from
    // the release after 1.8.0, whose archive has neither.
    platforms: [
        .macOS(.v13),
        .iOS(.v16),
        .tvOS(.v17),
    ],
    products: [
        .library(name: "Reactor", targets: ["Reactor"]),
        // Devices and a view, as their own product. `import Reactor` touches no
        // camera and no microphone, so an app that only receives media needs no
        // usage description in its Info.plist — which on iOS is a permission
        // prompt for every user and a line in App Store review. This is the same
        // split `reactor_sdk.audio_devices` has in Python.
        .library(name: "ReactorMedia", targets: ["ReactorMedia"]),
        // The seven examples, numbered as in sdks/python/examples/ so the set is
        // comparable across bindings at a glance. Product names carry the numbers
        // because that is what a reader types: `swift run 01_connect_and_receive`.
        // 00 is the docs quickstart: the code the quickstart page shows, built here.
        .executable(name: "00_quickstart", targets: ["Example00Quickstart"]),
        .executable(name: "01_connect_and_receive", targets: ["Example01ConnectAndReceive"]),
        .executable(name: "02_upload_image", targets: ["Example02UploadImage"]),
        .executable(name: "03_pause_and_resume", targets: ["Example03PauseAndResume"]),
        .executable(name: "04_publish_track", targets: ["Example04PublishTrack"]),
        .executable(name: "05_multi_connection", targets: ["Example05MultiConnection"]),
        .executable(name: "06_record_clip", targets: ["Example06RecordClip"]),
        .executable(name: "07_frame_metadata", targets: ["Example07FrameMetadata"]),
        // Beyond the seven: stepped generation, numbered as Python's 09.
        .executable(name: "09_stepped_generation", targets: ["Example09SteppedGeneration"]),
    ],
    targets: [
        // The C ABI, imported through a module map over the header the Rust
        // crate publishes. There is no hand-written copy of any signature here:
        // unlike the Python binding's ctypes declarations, the compiler derives
        // every one of them from crates/reactor-ffi/include/reactor_ffi.h, so a
        // signature that moves in the FFI is a compile error rather than a
        // corrupted stack at the call.
        //
        // The module map names no library to link: in this shape the library is
        // linked on the command line by scripts/swift.sh, and in the XCFramework
        // shape the archive carries it. Which of the two this is was decided
        // above, and the SDK's code is written against neither.
        ffiTarget,
        .target(
            name: "Reactor",
            dependencies: ["CReactorFFI"],
            path: "sdks/swift/Sources/Reactor",
            // The privacy manifest. It lives on this target because CReactorFFI
            // is a static library in an XCFramework, which cannot carry one.
            // The declaration is needed even though the newest build system
            // bundles an undeclared `PrivacyInfo.xcprivacy`: SwiftPM's `native`
            // build system leaves an undeclared one out, without a warning.
            resources: [.process("PrivacyInfo.xcprivacy")],
            // The frameworks libwebrtc needs at final link.
            //
            // A **static** library carries none of the link flags its build
            // emitted: `reactor-webrtc-sys`'s build.rs prints them for a cargo
            // link, and nothing survives into the archive. So the app that links
            // this package is where they have to be declared, which is here —
            // and a missing one is an undefined-symbol failure in the
            // *consumer's* build, naming a symbol they have never heard of.
            //
            // `Network` is on the iOS list because a link found it missing:
            // libwebrtc's RTCNetworkMonitor calls nw_path_monitor_create and
            // friends, and an iOS link without it fails with nine undefined
            // `_nw_*` symbols. build.rs did not emit it either at the time; it
            // has since reactor-webrtc 0.17.1.
            //
            // scripts/build-swift-xcframework.sh links the iOS device slice
            // and both tvOS slices against exactly this list, so a framework
            // going missing is a failed build here rather than a failed build
            // in someone's app.
            //
            // tvOS takes the iOS list: libwebrtc is built for it as an iOS
            // variant (gn's `target_os="ios"`, `target_platform="tvos"`), so it
            // is the same Objective-C SDK, network monitor and UIKit glue.
            linkerSettings: [
                .linkedLibrary("c++"),
                .linkedFramework("AVFoundation"),
                .linkedFramework("AudioToolbox"),
                .linkedFramework("CoreAudio"),
                .linkedFramework("CoreFoundation"),
                .linkedFramework("CoreGraphics"),
                .linkedFramework("CoreMedia"),
                .linkedFramework("CoreVideo"),
                .linkedFramework("Foundation"),
                .linkedFramework("Metal"),
                .linkedFramework("VideoToolbox"),
                .linkedFramework("Network", .when(platforms: [.iOS, .tvOS])),
                .linkedFramework("UIKit", .when(platforms: [.iOS, .tvOS])),
                .linkedFramework("AppKit", .when(platforms: [.macOS])),
                .linkedFramework("CoreImage", .when(platforms: [.macOS])),
                .linkedFramework("IOKit", .when(platforms: [.macOS])),
                .linkedFramework("IOSurface", .when(platforms: [.macOS])),
                .linkedFramework("OpenGL", .when(platforms: [.macOS])),
                .linkedFramework("QuartzCore", .when(platforms: [.macOS])),
                .linkedFramework("ScreenCaptureKit", .when(platforms: [.macOS])),
                .linkedFramework("Security", .when(platforms: [.macOS])),
                .linkedFramework("SystemConfiguration", .when(platforms: [.macOS])),
            ]
        ),
        .target(
            name: "ReactorMedia",
            dependencies: ["Reactor"],
            path: "sdks/swift/Sources/ReactorMedia",
            linkerSettings: [
                .linkedFramework("AVFoundation"),
                .linkedFramework("CoreMedia"),
                .linkedFramework("CoreVideo"),
            ]
        ),
        // Everything the examples share: reading the environment, counting
        // frames, and writing a PNG so a reader can see that what arrived was the
        // right something rather than merely something.
        .target(
            name: "ExampleSupport",
            dependencies: ["Reactor"],
            path: "sdks/swift/Examples/Support"
        ),
        // No ExampleSupport: the quickstart is self-contained, like the docs page.
        .executableTarget(
            name: "Example00Quickstart",
            dependencies: ["Reactor"],
            path: "sdks/swift/Examples/00_quickstart"
        ),
        .executableTarget(
            name: "Example01ConnectAndReceive",
            dependencies: ["Reactor", "ExampleSupport"],
            path: "sdks/swift/Examples/01_connect_and_receive"
        ),
        .executableTarget(
            name: "Example02UploadImage",
            dependencies: ["Reactor", "ExampleSupport"],
            path: "sdks/swift/Examples/02_upload_image"
        ),
        .executableTarget(
            name: "Example03PauseAndResume",
            dependencies: ["Reactor", "ExampleSupport"],
            path: "sdks/swift/Examples/03_pause_and_resume"
        ),
        .executableTarget(
            name: "Example04PublishTrack",
            dependencies: ["Reactor", "ExampleSupport"],
            path: "sdks/swift/Examples/04_publish_track"
        ),
        .executableTarget(
            name: "Example05MultiConnection",
            dependencies: ["Reactor", "ExampleSupport"],
            path: "sdks/swift/Examples/05_multi_connection"
        ),
        .executableTarget(
            name: "Example06RecordClip",
            dependencies: ["Reactor", "ExampleSupport"],
            path: "sdks/swift/Examples/06_record_clip"
        ),
        .executableTarget(
            name: "Example07FrameMetadata",
            dependencies: ["Reactor", "ExampleSupport"],
            path: "sdks/swift/Examples/07_frame_metadata"
        ),
        .executableTarget(
            name: "Example09SteppedGeneration",
            dependencies: ["Reactor", "ExampleSupport"],
            path: "sdks/swift/Examples/09_stepped_generation"
        ),
        .testTarget(
            name: "ReactorMediaTests",
            dependencies: ["ReactorMedia"],
            path: "sdks/swift/Tests/ReactorMediaTests"
        ),
        .testTarget(
            name: "ReactorTests",
            dependencies: ["Reactor", "CReactorFFI"],
            path: "sdks/swift/Tests/ReactorTests"
        ),
        // Connection setup, pacing, and media fixtures shared by
        // `IntegrationTests` and `EnduranceTests` below — a plain library
        // target, not a test target, specifically so both can depend on it:
        // see TestSupport/Fixtures.swift's own header comment for why a
        // *test*-target-on-*test*-target dependency (which `swift build`/
        // `swift test` do support) briefly broke `xcodebuild`'s package
        // resolution for the iOS Simulator job instead.
        .target(
            name: "TestSupport",
            dependencies: ["Reactor"],
            path: "sdks/swift/TestSupport"
        ),
        // Real FFI, real WebRTC, against a real model in production — not part
        // of the fast, hermetic FakeLibrary-based suites above. `swift.sh test`
        // skips this target explicitly; `swift.sh integration-tests` filters in
        // only this one. See TestSupport/Fixtures.swift.
        .testTarget(
            name: "IntegrationTests",
            dependencies: ["Reactor", "ExampleSupport", "TestSupport"],
            path: "sdks/swift/IntegrationTests",
            // -ObjC, not declared on the Reactor target itself: a static
            // library carries none of its build's flags (see that target's own
            // linkerSettings comment), and libwebrtc's Objective-C++ categories
            // — found the hard way, on the iOS Simulator run: a category
            // method (`+[UIDevice maxSupportedH264Profile]`) went unresolved
            // and crashed on load, because nothing in a normal link forces the
            // linker to pull in a .o file whose only content is a category. A
            // consumer app hits the same crash and fixes it the same way,
            // Apple's own documented answer for exactly this — but that fix
            // has to live in *their* Xcode project, not here: `unsafeFlags`
            // makes a target unusable as anyone's dependency, which the
            // Reactor/ReactorMedia products cannot afford. A test target is
            // never resolved as a dependency, so it can afford it, and README
            // carries the same requirement for consumers.
            // -Xlinker, not a bare "-ObjC": the plain `swift build`/`swift
            // test` driver (unlike xcodebuild) rejects an unrecognised raw
            // token in linkerSettings — found by running this exact target
            // through `swift test` after xcodebuild had already accepted it.
            linkerSettings: [.unsafeFlags(["-Xlinker", "-ObjC"])]
        ),
        // The endurance/leak suite's reporting layer: duration handling,
        // resource sampling, the trend/count assertions, and the JSON/
        // Markdown/text report rendering — see
        // sdks/swift/EnduranceReporting/Trends.swift and Report.swift's own
        // doc comments. A plain library target with **no** dependency on
        // `Reactor`/`CReactorFFI`, unlike every target below it: mirrors
        // `sdks/python/endurance-tests/trends.py`+`report.py` being
        // importable without a built `reactor_sdk`, so this layer's own
        // unit tests (`EnduranceReportingTests` below) need no live service
        // or native library either.
        .target(
            name: "EnduranceReporting",
            path: "sdks/swift/EnduranceReporting"
        ),
        .testTarget(
            name: "EnduranceReportingTests",
            dependencies: ["EnduranceReporting"],
            path: "sdks/swift/EnduranceReportingTests"
        ),
        // The Swift SDK's endurance/leak suite. Real FFI, real WebRTC, against
        // reactor/echo in production, watching resource usage for growth
        // across a long-lived session and repeated connect/disconnect
        // cycles — not part of the fast, hermetic suites above, and not
        // filtered in by `swift.sh integration-tests` either. Depends on
        // `TestSupport` (see that target's own comment above) for
        // `withConnectedReactor`, `pacedConnect`, `MediaFixtures` rather
        // than re-deriving connection setup, pacing, and media fixtures —
        // the same reasoning `sdks/python/endurance-tests/helpers.py` gives
        // for importing straight from `../integration-tests/conftest.py` —
        // and on `EnduranceReporting` for everything that doesn't need a
        // live `Reactor` (see that target's own comment above).
        .testTarget(
            name: "EnduranceTests",
            dependencies: ["Reactor", "ExampleSupport", "TestSupport", "EnduranceReporting"],
            path: "sdks/swift/EnduranceTests",
            linkerSettings: [.unsafeFlags(["-Xlinker", "-ObjC"])]
        ),
    ]
)
