// 00 · Quickstart — the program the docs quickstart shows, kept here so CI
// builds it against the SDK.
//
// FastH3-Omni starts idle. After connect() reaches ready, this enables autoplay
// and queues one eight-second clip, then prints the size of each decoded video
// frame as the clip streams. The audio on `main_audio` is not received.
//
//     export REACTOR_API_KEY=rk_...
//     scripts/swift.sh run 00_quickstart
//
// Docs: https://docs.reactor.inc/quickstart
//       https://docs.reactor.inc/model-api-reference/fast-h3-omni/overview

// docs:start quickstart
import Foundation
import Reactor

guard let apiKey = ProcessInfo.processInfo.environment["REACTOR_API_KEY"] else {
    fatalError("set REACTOR_API_KEY")
}
let reactor = try await Reactor(model: "reactor/fast-h3-omni", apiKey: apiKey)

do {
    try await reactor.connect()

    // Could just as well be registered before connect() — Swift accepts any
    // track name until the session declares its tracks.
    let output = try reactor.track("main_video")
    let frames = try output.onFrame { frame in
        print("Frame: \(frame.width)x\(frame.height)")
    }

    try await reactor.sendCommand("set_autoplay", ["enabled": true])
    try await reactor.sendCommand(
        "enqueue",
        [
            "prompt":
                "A river winds through an alpine valley. The camera glides forward as water rushes and birds call.",
            "seconds": 8,
        ])

    print("Waiting for the clip. Press Enter to disconnect.")
    _ = await Task.detached { readLine() }.value
    // Keeps the frame handler registered until Enter.
    withExtendedLifetime(frames) {}
} catch {
    print("failed: \(error)")
}
// Disconnect on every path: a client that goes away without disconnecting
// leaves the session running.
try? await reactor.disconnect()
// docs:end quickstart
