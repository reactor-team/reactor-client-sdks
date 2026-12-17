// 10 · Streams — a run of audio with a start and an end. Experimental.
//
//     export REACTOR_API_KEY=rk_...
//     REACTOR_MODEL=owner/model scripts/swift.sh run 10_stream
//
// A stream sends one input track a run of frames on the data channel, as fast
// as you have them, with an explicit end: one reply of speech, say, that a
// talking-avatar model starts rendering before the whole reply has arrived. The
// model reads every frame tagged with the stream's id, then an end frame, so it
// never has to guess where a reply stops from silence.
//
// A stream needs no `publish()`. It needs reactor-runtime 3.13.0 or later, which
// takes streams on every input track; on an older runtime `openStream()` throws.
//
// Set REACTOR_INPUT_TRACK to the model's input audio track (default
// `agent_audio`). This sends two replies of a tone, each written in 100 ms
// pieces as fast as the SDK takes them.

import ExampleSupport
import Foundation
import Reactor

/// Mono int16 PCM of a sine at `hz`.
func tone(_ hz: Double, seconds: Double, rate: Int) -> [Int16] {
    (0..<Int(Double(rate) * seconds)).map { i in
        Int16(8000 * sin(2 * Double.pi * hz * Double(i) / Double(rate)))
    }
}

await runExample {
    let environment = ProcessInfo.processInfo.environment
    guard let model = environment["REACTOR_MODEL"], !model.isEmpty else {
        fail("set REACTOR_MODEL to a model with an input audio track, as owner/name")
    }
    let inputTrack = environment["REACTOR_INPUT_TRACK"].flatMap { $0.isEmpty ? nil : $0 }
    let rate: UInt32 = 24000
    let piece = Int(rate) / 10  // 100 ms of samples

    let reactor = try await connectedClient(model: model)
    defer { reactor.close() }
    // A refused stream arrives on onError as streamRefused, naming it.
    let subscriptions = watch(reactor)

    try await reactor.connect()
    // Past connect() the session exists on the server: a failure below still
    // ends it, or it would linger until it expired.
    do {
        print("session: \(reactor.sessionID ?? "none")")

        // docs:start stream-audio
        let track = try reactor.track(inputTrack ?? "agent_audio")
        for hz in [440.0, 660.0] {
            let reply = try track.openStream()
            let pcm = tone(hz, seconds: 2, rate: Int(rate))
            for start in stride(from: 0, to: pcm.count, by: piece) {
                let chunk = Array(pcm[start..<min(start + piece, pcm.count)])
                try reply.write(chunk, sampleRate: rate)
            }
            // The model reads the end frame after the last piece. A stream released
            // without end(), after a write that threw, say, is ended best effort.
            try reply.end()
            print("sent \(reply.id): 2 s at \(Int(hz)) Hz")
        }
        // docs:end stream-audio

        try await hold(5, "letting the model render the replies")
        try await reactor.disconnect()
    } catch {
        try? await reactor.disconnect()
        throw error
    }
    _ = subscriptions
}
