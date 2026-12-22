#!/usr/bin/env bash
#
# The Swift SDK's toolchain entry point: format, lint, build, test.
#
# One script with four subcommands rather than four scripts, because all four
# need the answer to the same question first — is there a Swift toolchain on
# this machine? `mise run lint` and `mise run test` are aggregates a contributor
# runs on Linux, where there usually is not one, so a missing toolchain skips
# with a reason rather than failing the whole aggregate. CI runs the Swift job on
# macOS and sets REACTOR_REQUIRE_SWIFT, which turns that skip back into a
# failure: a gate that quietly checks nothing is worse than no gate. The C++
# SDK's clang-tidy step does the same thing for the same reason.
#
# It lives in scripts/ rather than in mise.toml because a task's `run` is handed
# to /bin/sh, which on a Debian runner is dash and refuses `set -o pipefail` —
# a gate written inline would pass on a laptop and die on its first line in CI.

set -euo pipefail

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"

# Every task here is the development loop, and Package.swift asks. Set now rather
# than on the day it starts to matter: the moment a release fills in the
# manifest's `releasedFFI`, an unset variable would quietly send `swift test` off
# to download a published XCFramework instead of linking the cargo build the
# contributor just made — which is the one thing this script exists to link.
export REACTOR_SWIFT_DEV=1
FORMAT_CONFIG="$REPO_ROOT/sdks/swift/.swift-format"

usage() {
    echo "usage: ${0##*/} <format|lint|build|build-ios|build-tvos|privacy-manifest|test|test-tvos-simulator|integration-tests|integration-tests-ios-simulator|endurance-tests|run <example> [args...]>" >&2
    exit 2
}

# Print the path to a Swift toolchain executable, or nothing if it is absent.
# `command -v` first so a toolchain on PATH wins (a Linux contributor, or a
# swift.org toolchain on macOS); xcrun second, which is where Xcode keeps its
# own copy of swift-format.
# Whether the integration suites run against a local runtime (REACTOR_LOCAL),
# spelled the way every other suite accepts it.
is_local() {
    case "${REACTOR_LOCAL:-}" in
        1 | true | TRUE | True) return 0 ;;
        *) return 1 ;;
    esac
}

find_tool() {
    local name="$1" path
    if path="$(command -v "$name" 2>/dev/null)"; then
        echo "$path"
        return 0
    fi
    if path="$(xcrun --find "$name" 2>/dev/null)"; then
        echo "$path"
        return 0
    fi
    return 1
}

# Resolve a tool, or decide what a missing one means — and leave the path in
# $TOOL rather than on stdout.
#
# Deliberately not `path="$(require_tool swift)"`: a command substitution runs in
# a subshell, so the `exit 0` below would end only that subshell. The caller
# would then take the skip message for a path and fail with status 127 — the
# skip this exists to provide, turned into the failure it exists to prevent. A
# function body is not a subshell, so called plainly, both exits are this
# script's.
resolve_tool() {
    local name="$1"
    if TOOL="$(find_tool "$name")"; then
        return 0
    fi
    if [ -n "${REACTOR_REQUIRE_SWIFT:-}" ]; then
        echo "swift.sh: $name is missing, and REACTOR_REQUIRE_SWIFT is set." >&2
        echo "  Install Xcode (macOS) or a swift.org toolchain, or unset the variable." >&2
        exit 1
    fi
    echo "swift.sh: skipping - no $name on this machine (set REACTOR_REQUIRE_SWIFT to make this a failure)"
    exit 0
}

# A device SDK from Xcode, or a decision about its absence: `iphoneos` (iPhoneOS)
# or `appletvos` (AppleTVOS), by xcrun's name and then the one a person reads.
# The path is left in $DEVICE_SDK. Same shape and same reasons as resolve_tool
# above, including why it is not a command substitution.
resolve_device_sdk() {
    local sdk="$1" label="$2"
    if DEVICE_SDK="$(xcrun --sdk "$sdk" --show-sdk-path 2>/dev/null)" && [ -d "$DEVICE_SDK" ]; then
        return 0
    fi
    if [ -n "${REACTOR_REQUIRE_SWIFT:-}" ]; then
        echo "swift.sh: no $label SDK, and REACTOR_REQUIRE_SWIFT is set." >&2
        echo "  Install Xcode — the Command Line Tools alone carry only the macOS SDK." >&2
        exit 1
    fi
    echo "swift.sh: skipping - no $label SDK on this machine (set REACTOR_REQUIRE_SWIFT to make this a failure)"
    exit 0
}

# The xcodebuild flag for SIMULATOR_DESTINATION_TIMEOUT: how many seconds
# xcodebuild searches for a Simulator destination before it gives up. Empty when
# the variable is unset, which leaves xcodebuild's own wait of about a minute, so
# a mistyped destination or a missing runtime on a contributor's Mac still fails
# quickly. CI sets the variable where a hosted runner has taken longer than that
# to list its simulators (ci.yml's swift-tvos-simulator job).
destination_timeout_flags=()
if [ -n "${SIMULATOR_DESTINATION_TIMEOUT:-}" ]; then
    destination_timeout_flags=(-destination-timeout "$SIMULATOR_DESTINATION_TIMEOUT")
fi

# What CoreSimulator lists, to stderr, for a run where xcodebuild found no
# destination. Whether the runtimes and devices were there at all tells a
# simulator service that is slow or stuck from a destination that names nothing.
#
# simctl asks the service xcodebuild just gave up on, so each call is ended
# after a minute: the alarm perl sets outlives its exec. A job that fails is
# better than one that waits out the runner's own limit for a listing.
print_simulator_state() {
    local simctl_bin what
    if ! simctl_bin="$(xcrun --find simctl 2>/dev/null)"; then
        echo "swift.sh: no simctl to list the simulators with." >&2
        return 0
    fi
    for what in runtimes devices; do
        echo "swift.sh: simctl list $what:" >&2
        perl -e 'alarm shift; exec @ARGV' 60 "$simctl_bin" list "$what" >&2 \
            || echo "swift.sh: simctl list $what failed, or gave no answer in 60 seconds (status $?)." >&2
    done
}

# The device triple to build for on one platform (`iOS` or `tvOS`, as the
# manifest spells it), with the floor Package.swift declares rather than a
# number repeated here — a manifest that raises its floor must not leave this
# building against the old one.
device_triple() {
    local platform="$1" major os
    major="$(sed -n 's/.*\.'"$platform"'(\.v\([0-9][0-9]*\)).*/\1/p' "$REPO_ROOT/Package.swift" | head -1)"
    if [ -z "$major" ]; then
        echo "swift.sh: Package.swift declares no .$platform platform, so there is nothing to build." >&2
        exit 1
    fi
    os="$(printf '%s' "$platform" | tr '[:upper:]' '[:lower:]')"
    echo "arm64-apple-$os$major.0"
}

# The targets behind this manifest's library products, read from the manifest for
# the same reason build-swift-xcframework.sh reads its framework list there: a
# second copy is a second thing to forget, and this one grows with the stack.
#
# Libraries only, and targets rather than products: `swift build --product` also
# links the example executables, and an example is a command-line tool that has
# no business being built for a phone.
library_targets() {
    sed -n 's/.*\.library(name: "[^"]*", targets: \["\([^"]*\)"\].*/\1/p' "$REPO_ROOT/Package.swift"
}

# Compile the library targets for one device triple against its SDK.
#
# Compiled, not linked: these are library targets, and an app is what links. So
# this needs no Rust toolchain and no libreactor_ffi for the device, which is
# what keeps it a cheap check rather than an XCFramework build.
build_libraries_for_device() {
    local swift_bin="$1" triple="$2" sdk="$3" target
    while IFS= read -r target; do
        [ -n "$target" ] || continue
        echo "swift.sh: building $target for $triple"
        "$swift_bin" build --package-path "$REPO_ROOT" \
            --triple "$triple" --sdk "$sdk" --target "$target"
    done < <(library_targets)
}

# Every tracked or newly added Swift file the SDK owns. --others so a file that
# is new and not yet `git add`ed is covered too: plain `git ls-files` lists only
# tracked files, which is a false green precisely when a file is most likely to
# need the check.
swift_files() {
    git -C "$REPO_ROOT" ls-files --cached --others --exclude-standard \
        'Package.swift' 'sdks/swift/**/*.swift'
}

collect_files() {
    files=()
    while IFS= read -r file; do
        [ -n "$file" ] && files+=("$file")
    done < <(swift_files)
}

# Where libreactor_ffi lives, in the order the README documents:
#
#   1. REACTOR_FFI_LIB — a path to the library file, the same override the
#      Python SDK reads, so one variable points every binding at one build;
#   2. target/release in this checkout, i.e. what `mise run build:ffi` produces.
#
# The XCFramework will slot in as the answer for a *consumer* when packaging
# lands; this is the development loop, where the library is a cargo build.
#
# Leaves the resolved library in $FFI_LIB and its directory in $FFI_DIR, and
# returns 1 when there is none. Both, because they answer different questions:
# the linker is handed the file, the loader is handed the directory. And set
# rather than printed, for the same reason as resolve_tool above — a caller
# writing `dir="$(...)"` would run the `exit 1` below in a subshell, and a
# REACTOR_FFI_LIB pointing at nothing would read as "no library here" and
# silently build without it.
find_ffi_library() {
    local names=(libreactor_ffi.dylib libreactor_ffi.so) name

    if [ -n "${REACTOR_FFI_LIB:-}" ]; then
        if [ ! -f "$REACTOR_FFI_LIB" ]; then
            echo "swift.sh: REACTOR_FFI_LIB is set to '$REACTOR_FFI_LIB', which is not a file." >&2
            exit 1
        fi
        FFI_DIR="$(cd "$(dirname "$REACTOR_FFI_LIB")" && pwd)"
        FFI_LIB="$FFI_DIR/$(basename "$REACTOR_FFI_LIB")"
        return 0
    fi

    for name in "${names[@]}"; do
        if [ -f "$REPO_ROOT/target/release/$name" ]; then
            FFI_DIR="$REPO_ROOT/target/release"
            FFI_LIB="$FFI_DIR/$name"
            return 0
        fi
    done

    return 1
}

# The test binary links libreactor_ffi, so a missing library is a link error
# rather than a skipped assertion. Same deal as a missing toolchain: skip with
# the fix in the message, unless CI has said otherwise — and, like resolve_tool,
# called plainly so that both exits below are this script's.
resolve_ffi_library() {
    if find_ffi_library; then
        return 0
    fi
    if [ -n "${REACTOR_REQUIRE_SWIFT:-}" ]; then
        echo "swift.sh: no libreactor_ffi found, and REACTOR_REQUIRE_SWIFT is set." >&2
        echo "  Build it with 'mise run build:ffi', or point REACTOR_FFI_LIB at one." >&2
        exit 1
    fi
    echo "swift.sh: skipping - no libreactor_ffi to link against. Run 'mise run build:ffi' first."
    exit 0
}

# Link flags for a library that is not installed anywhere the linker looks by
# default. They are passed on the command line rather than declared in
# Package.swift on purpose: `unsafeFlags` in a manifest makes the package
# unusable as anyone's dependency, and this path exists only for the development
# loop. A consumer gets the library from the XCFramework instead.
#
# The library is named by path rather than as `-L$dir -lreactor_ffi`, because
# REACTOR_FFI_LIB is documented as a path to a *file*: pointed at a renamed or
# versioned build, `-lreactor_ffi` would either resolve to a different library
# sitting in the same directory or find nothing at all, and the override would
# be silently ignored either way. -rpath stays the directory — that is where the
# loader looks later, and it is a directory by definition.
ffi_link_flags() {
    printf '%s\n' -Xlinker "$FFI_LIB" -Xlinker -rpath -Xlinker "$FFI_DIR"
}

collect_link_flags() {
    link_flags=()
    while IFS= read -r flag; do
        [ -n "$flag" ] && link_flags+=("$flag")
    done < <(ffi_link_flags)
}

case "${1:-}" in
    format)
        resolve_tool swift-format
        formatter="$TOOL"
        collect_files
        [ ${#files[@]} -eq 0 ] && exit 0
        (cd "$REPO_ROOT" && "$formatter" format --in-place --configuration "$FORMAT_CONFIG" "${files[@]}")
        ;;
    lint)
        resolve_tool swift-format
        formatter="$TOOL"
        collect_files
        [ ${#files[@]} -eq 0 ] && exit 0
        # --strict makes a lint finding an error rather than a warning, which is
        # what makes this a gate.
        (cd "$REPO_ROOT" && "$formatter" lint --strict --configuration "$FORMAT_CONFIG" "${files[@]}")
        ;;
    build)
        resolve_tool swift
        swift_bin="$TOOL"
        # A library target is compiled, not linked, so this stays useful without
        # a native library — the flags are added only when there is one.
        if find_ffi_library; then
            collect_link_flags
            "$swift_bin" build --package-path "$REPO_ROOT" "${link_flags[@]}"
        else
            "$swift_bin" build --package-path "$REPO_ROOT"
        fi
        ;;
    build-ios)
        resolve_tool swift
        swift_bin="$TOOL"
        resolve_device_sdk iphoneos iPhoneOS
        triple="$(device_triple iOS)"
        # It exists because nothing else compiles the `#if os(iOS)` branches at
        # all — the audio session, the interruption handler, the capture
        # rotation. Building only for the host means that code is reviewed and
        # never once seen by a compiler.
        build_libraries_for_device "$swift_bin" "$triple" "$DEVICE_SDK"
        ;;
    build-tvos)
        resolve_tool swift
        swift_bin="$TOOL"
        resolve_device_sdk appletvos AppleTVOS
        triple="$(device_triple tvOS)"
        # build-ios's twin, and for the Swift sources the only tvOS compile
        # there is: the XCFramework's tvOS slices are the Rust library, and no
        # other task compiles Swift for an Apple TV. Without this, the
        # `os(tvOS)` branches and the `@available(tvOS, unavailable)` on
        # `Camera` and `Microphone` are checked by nobody, and the platform
        # Package.swift declares can stop compiling without a single gate
        # noticing.
        build_libraries_for_device "$swift_bin" "$triple" "$DEVICE_SDK"
        ;;
    privacy-manifest)
        # That the built package carries PrivacyInfo.xcprivacy, and that it
        # declares what scripts/check-privacy-manifest.py expects. The file
        # sitting in Sources/ proves nothing: what reaches an app is the copy
        # the build puts in the Reactor target's resource bundle.
        resolve_tool swift
        swift_bin="$TOOL"
        # The declaration first, as SwiftPM reads it. The bundle cannot stand in
        # for it: the newest build system bundles a PrivacyInfo.xcprivacy that
        # Package.swift does not declare, and SwiftPM's `native` build system
        # leaves an undeclared one out without a warning. A bundle built here
        # can carry a manifest that an app built another way would not.
        "$swift_bin" package --package-path "$REPO_ROOT" dump-package \
            | python3 -c '
import json, sys

targets = {target["name"]: target for target in json.load(sys.stdin)["targets"]}
resources = [resource["path"] for resource in targets["Reactor"].get("resources", [])]
if "PrivacyInfo.xcprivacy" not in resources:
    sys.exit(
        "swift.sh: Package.swift does not declare PrivacyInfo.xcprivacy as a"
        " resource of the Reactor target"
    )
'
        # Only the target that carries it. A library target is compiled, not
        # linked, so this needs no native library.
        "$swift_bin" build --package-path "$REPO_ROOT" --target Reactor
        bin_path="$("$swift_bin" build --package-path "$REPO_ROOT" --show-bin-path)"
        # SwiftPM names the bundle <package>_<target>.bundle. Inside it the
        # layout differs between toolchains (flat on some, Contents/Resources/
        # on others), so the manifest is found rather than spelled out.
        #
        # The search starts at the bundle, not at the bin path: once the tests
        # are built, each test bundle beside it carries a copy of it, and a
        # search from the bin path would count those too. No bundle at all is
        # zero manifests.
        bundle="reactor-sdk_Reactor.bundle"
        manifests=()
        if [ -d "$bin_path/$bundle" ]; then
            while IFS= read -r manifest; do
                [ -n "$manifest" ] && manifests+=("$manifest")
            done < <(find "$bin_path/$bundle" -name PrivacyInfo.xcprivacy)
        fi
        if [ ${#manifests[@]} -ne 1 ]; then
            echo "swift.sh: expected one PrivacyInfo.xcprivacy in $bundle under $bin_path, found ${#manifests[@]}" >&2
            exit 1
        fi
        # plutil is macOS's. Where there is none, the checker's own parse is
        # the only syntax check.
        if command -v plutil >/dev/null 2>&1; then
            plutil -lint "${manifests[0]}"
        fi
        python3 "$REPO_ROOT/scripts/check-privacy-manifest.py" "${manifests[0]}"
        ;;
    test)
        resolve_tool swift
        swift_bin="$TOOL"
        resolve_ffi_library
        collect_link_flags
        # IntegrationTests and EnduranceTests are both real FFI against a real
        # model in production — neither is part of this fast, hermetic
        # FakeLibrary suite. --skip by target name, the same separation
        # sdks/python/integration-tests/ and sdks/js/integration-tests/ keep
        # from their own unit suites.
        "$swift_bin" test --package-path "$REPO_ROOT" --skip IntegrationTests \
            --skip EnduranceTests "${link_flags[@]}"
        ;;
    integration-tests)
        resolve_tool swift
        swift_bin="$TOOL"
        resolve_ffi_library
        collect_link_flags
        # The macOS run: real FFI, real WebRTC, against a real model in
        # production. Needs INTEGRATION_TESTS_REACTOR_API_KEY (or
        # REACTOR_LOCAL=1) — see IntegrationTests/Fixtures.swift.
        #
        # scripts/retry.sh wraps this whole invocation: `swift test`
        # rebuilds incrementally (fast, no-op if nothing changed), so a
        # retry on a transient live-model failure never re-pays for a full
        # build. Identically for every SDK — see the sdk-from-ffi skill's
        # "Integration-test retries" section before adding a
        # framework-specific retry back.
        # A local runtime serves one session, and Swift Testing runs tests in
        # parallel by default: run them one at a time against it.
        serial_flags=()
        if is_local; then
            serial_flags=(--no-parallel)
        fi
        "$REPO_ROOT/scripts/retry.sh" "$swift_bin" test --package-path "$REPO_ROOT" \
            --filter IntegrationTests ${serial_flags[@]+"${serial_flags[@]}"} "${link_flags[@]}"
        ;;
    endurance-tests)
        resolve_tool swift
        swift_bin="$TOOL"
        resolve_ffi_library
        collect_link_flags
        # The endurance/leak suite: real FFI, real WebRTC, against a real
        # model in production, run for minutes to hours rather than
        # seconds. Needs INTEGRATION_TESTS_REACTOR_API_KEY (or
        # REACTOR_LOCAL=1) and, to actually loop for a while,
        # ENDURANCE_DURATION_SECONDS — see EnduranceTests/Helpers.swift's
        # own docs. macOS only, deliberately (see
        # EnduranceTests/README.md) — no iOS Simulator variant, unlike
        # integration-tests.
        "$swift_bin" test --package-path "$REPO_ROOT" --filter EnduranceTests \
            "${link_flags[@]}"
        ;;
    integration-tests-ios-simulator)
        # The same suite, same source, run through xcodebuild against an iOS
        # Simulator destination — a real, hardware-free check that the iOS slice
        # of the XCFramework actually links and behaves like the macOS slice
        # against a live session. Needs the XCFramework built first
        # (`mise run build:xcframework`): REACTOR_XCFRAMEWORK points
        # Package.swift's binaryTarget at it, so xcodebuild picks the right
        # slice for the destination on its own — no raw linker flags to thread
        # through a build system that isn't `swift build`.
        #
        # Three steps, not one `xcodebuild test` — found the hard way: a
        # Simulator test bundle runs as its own sandboxed process, which does
        # **not** inherit this shell's environment. Neither `INTEGRATION_TESTS_
        # REACTOR_API_KEY=... xcodebuild test` nor the commonly-cited
        # `SIMCTL_CHILD_*` prefix reaches it. The one thing that does: build the
        # test bundle first, inject the variable into its own .xctestrun
        # (xcodebuild's on-disk description of exactly which environment each
        # test target launches with), then run from that file without
        # rebuilding.
        resolve_tool xcodebuild
        xcodebuild_bin="$TOOL"
        : "${REACTOR_XCFRAMEWORK:?set REACTOR_XCFRAMEWORK to the archive mise run build:xcframework produces}"
        : "${SIMULATOR_DESTINATION:=platform=iOS Simulator,name=iPhone 17,OS=latest}"
        # REACTOR_LOCAL=1 is a real alternative, not just words in the error
        # message below — found missing by Codex review on this PR, which also
        # caught that this whole shell's environment isn't the Simulator
        # process's: the injection loop further down is what actually makes
        # either path reach it.
        if ! is_local && [ -z "${INTEGRATION_TESTS_REACTOR_API_KEY:-}" ]; then
            echo "swift.sh: set INTEGRATION_TESTS_REACTOR_API_KEY, or REACTOR_LOCAL=1 for a local coordinator." >&2
            exit 1
        fi

        derived_data="$(mktemp -d)"
        trap 'rm -rf "$derived_data"' EXIT

        (
            cd "$REPO_ROOT"
            REACTOR_XCFRAMEWORK="$REACTOR_XCFRAMEWORK" "$xcodebuild_bin" build-for-testing \
                -scheme reactor-sdk-Package \
                -destination "$SIMULATOR_DESTINATION" \
                ${destination_timeout_flags[@]+"${destination_timeout_flags[@]}"} \
                -derivedDataPath "$derived_data" \
                -only-testing:IntegrationTests \
                -skipMacroValidation
        )

        xctestrun="$(find "$derived_data/Build/Products" -maxdepth 1 -name '*.xctestrun' | head -1)"
        if [ -z "$xctestrun" ]; then
            echo "swift.sh: build-for-testing produced no .xctestrun file." >&2
            exit 1
        fi
        # Not just TestTargets index 0: that assumption held while
        # IntegrationTests was the package's only test target, but
        # EnduranceTests now exists as a second one in the same scheme —
        # -only-testing:IntegrationTests above restricts which target
        # actually *runs*, not how many entries build-for-testing's own
        # .xctestrun lists, so a hardcoded index 0 can silently inject into
        # the wrong target's environment (found the hard way: real CI
        # runs on this PR started failing every IntegrationTests case on
        # a missing API key once EnduranceTests existed). Inject into
        # every TestTargets entry instead — harmless for one that never
        # runs, no worse than the single-target case for the one that does.
        target_indices="$(plutil -convert json -o - "$xctestrun" \
            | jq -r '.TestConfigurations[0].TestTargets | keys[]')"
        for var in INTEGRATION_TESTS_REACTOR_API_KEY REACTOR_LOCAL REACTOR_API_URL; do
            value="$(eval "printf '%s' \"\${$var:-}\"")"
            [ -n "$value" ] || continue
            while IFS= read -r idx; do
                [ -n "$idx" ] || continue
                /usr/libexec/PlistBuddy -c \
                    "Add :TestConfigurations:0:TestTargets:$idx:EnvironmentVariables:$var string $value" \
                    "$xctestrun"
            done <<<"$target_indices"
        done

        # scripts/retry.sh wraps only this run step, not build-for-testing
        # above it — a transient live-model failure shouldn't re-pay for a
        # Simulator build. Identically for every SDK — see the sdk-from-ffi
        # skill's "Integration-test retries" section before adding a
        # framework-specific retry back.
        # One test at a time against a local runtime, as in integration-tests.
        serial_flags=()
        if is_local; then
            serial_flags=(-parallel-testing-enabled NO)
        fi
        "$REPO_ROOT/scripts/retry.sh" "$xcodebuild_bin" test-without-building \
            -xctestrun "$xctestrun" \
            -destination "$SIMULATOR_DESTINATION" \
            ${destination_timeout_flags[@]+"${destination_timeout_flags[@]}"} \
            -only-testing:IntegrationTests ${serial_flags[@]+"${serial_flags[@]}"}
        ;;
    test-tvos-simulator)
        # The unit suites on a tvOS Simulator destination, through xcodebuild
        # and Package.swift. Nothing else has SwiftPM pick the XCFramework's
        # tvOS simulator slice for a destination, link it into the examples
        # and the test bundles, and run code from it: the XCFramework build
        # links that slice with the linker directly, and build-tvos compiles
        # the libraries and links nothing. Needs the XCFramework built first
        # (`mise run build:xcframework:tvos-only` is enough).
        #
        # The unit targets, as in `test` above: IntegrationTests and
        # EnduranceTests want a live model.
        #
        # -ObjC as a build setting, because the unit targets do not declare it
        # the way IntegrationTests does in Package.swift. Without it a test
        # bundle that links the tvOS slice crashes on load, on the libwebrtc
        # category method an app's binary would miss too. `swift test` on a
        # Mac links the cargo-built library and needs no such flag, so it
        # stays out of the manifest.
        resolve_tool xcodebuild
        xcodebuild_bin="$TOOL"
        # Relative to the package root, as SwiftPM wants a local binary
        # target's path, and where build-swift-xcframework.sh leaves it.
        : "${REACTOR_XCFRAMEWORK:=target/xcframework/ReactorFFI.xcframework}"
        : "${SIMULATOR_DESTINATION:=platform=tvOS Simulator,name=Apple TV 4K (3rd generation),OS=latest}"
        if ! (cd "$REPO_ROOT" && [ -d "$REACTOR_XCFRAMEWORK" ]); then
            echo "swift.sh: no XCFramework at $REACTOR_XCFRAMEWORK." >&2
            echo "  Build it first: mise run build:xcframework:tvos-only" >&2
            exit 1
        fi

        derived_data="$(mktemp -d)"
        trap 'rm -rf "$derived_data"' EXIT

        status=0
        (
            # Spelled out: `set -e` does not apply inside a subshell whose
            # status is tested, as the `||` below tests this one's.
            cd "$REPO_ROOT" || exit 1
            # $(inherited) is for Xcode to expand, not the shell.
            # shellcheck disable=SC2016
            REACTOR_XCFRAMEWORK="$REACTOR_XCFRAMEWORK" "$xcodebuild_bin" test \
                -scheme reactor-sdk-Package \
                -destination "$SIMULATOR_DESTINATION" \
                ${destination_timeout_flags[@]+"${destination_timeout_flags[@]}"} \
                -derivedDataPath "$derived_data" \
                -skip-testing:IntegrationTests \
                -skip-testing:EnduranceTests \
                -skipMacroValidation \
                'OTHER_LDFLAGS=$(inherited) -Xlinker -ObjC'
        ) || status=$?
        # 70 is xcodebuild finding no destination (seen on Xcode 26.6 to 27.3).
        # The one time CI hit it, xcodebuild listed no simulator for any
        # platform, which does not say why. Only for 70: any other failure, a
        # failing test among them, keeps its own output last.
        if [ "$status" -eq 70 ]; then
            echo "swift.sh: xcodebuild found no destination (exit 70). What CoreSimulator lists:" >&2
            print_simulator_state
        fi
        [ "$status" -eq 0 ] || exit "$status"
        ;;
    run)
        # `swift run 01_connect_and_receive` on its own fails with a wall of
        # undefined `_reactor_*` symbols: an example is an executable, so it
        # links the native library, and nothing tells the linker where it is.
        # A consumer never sees this — they get the library from the XCFramework
        # — so rather than teach every reader a long command line, the examples
        # are run through here.
        shift
        [ "$#" -gt 0 ] || {
            echo "usage: swift.sh run <example> [args...]" >&2
            echo "  e.g. swift.sh run 01_connect_and_receive" >&2
            exit 2
        }
        swift_bin="$(require_tool swift)"
        ffi_dir="$(require_ffi_library)"
        collect_link_flags "$ffi_dir"
        "$swift_bin" run --package-path "$REPO_ROOT" "${link_flags[@]}" "$@"
        ;;
    *)
        usage
        ;;
esac
