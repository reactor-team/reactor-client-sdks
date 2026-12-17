import Foundation
import Testing

@testable import Reactor

@Suite("Streams")
struct StreamTests {

    private func makeClient(fake: FakeLibrary) throws -> Reactor {
        try Reactor(
            model: "owner/avatar",
            jwt: nil,
            apiURL: Reactor.defaultAPIURL,
            local: false,
            eventQueue: nil,
            ffi: fake.table)
    }

    /// An input track of each kind, and an output track.
    private func declaringSession(_ fake: FakeLibrary) {
        fake.setTracks([
            (name: "mic", kind: "audio", direction: "sendonly"),
            (name: "camera", kind: "video", direction: "sendonly"),
            (name: "main_video", kind: "video", direction: "recvonly"),
        ])
        fake.setStatus("ready")
    }

    /// What the runtime's refusal of `stream-1` looks like once the core has it.
    private let refused =
        #"{"code":"stream_refused","message":"the runtime refused stream 'stream-1' on "#
        + #"track 'mic'","recoverable":false,"track":"mic","stream_id":"stream-1"}"#

    // MARK: - Opening

    @Test("an input track opens a stream without being published, and reads its id")
    func opensWithoutPublishing() throws {
        let fake = FakeLibrary()
        declaringSession(fake)
        let client = try makeClient(fake: fake)
        defer { client.close() }

        let mic = try client.track("mic")
        #expect(!mic.published)

        // A stream's first frames give the track to this client, so the publish
        // pushFrame requires would claim the slot for nothing.
        let stream = try mic.openStream()

        #expect(stream.id == "stream-1")
        #expect(stream.trackName == "mic")
        #expect(fake.streamCalls == [.open(track: "mic")])
        #expect(fake.publishCalls.isEmpty)
    }

    @Test("a recvonly track is refused before the library is asked")
    func recvonlyIsRefused() throws {
        let fake = FakeLibrary()
        declaringSession(fake)
        let client = try makeClient(fake: fake)
        defer { client.close() }

        do {
            _ = try client.track("main_video").openStream()
            Issue.record("expected a throw")
        } catch let error as ReactorError {
            #expect(error.code == .invalidState)
            #expect(error.message.contains("recvonly"))
            #expect(error.message.contains("onFrame"))
        }
        #expect(fake.streamCalls.isEmpty)
    }

    @Test("a refusal from the core is thrown typed, and its error object freed")
    func coreRefusalIsTypedAndFreed() throws {
        let fake = FakeLibrary()
        declaringSession(fake)
        fake.openStreamFailure =
            #"{"code":"INVALID_STATE","message":"the runtime takes no streams on 'mic'","#
            + #""recoverable":false}"#
        let client = try makeClient(fake: fake)
        defer { client.close() }

        do {
            _ = try client.track("mic").openStream()
            Issue.record("expected a throw")
        } catch let error as ReactorError {
            #expect(error.code == .invalidState)
            #expect(error.message.contains("takes no streams"))
        }
        #expect(fake.freedStreamErrors == 1)
        #expect(fake.liveStreamErrors == 0)
    }

    @Test("a closed client opens nothing")
    func closedClientIsRefused() throws {
        let fake = FakeLibrary()
        declaringSession(fake)
        let client = try makeClient(fake: fake)
        let mic = try client.track("mic")
        client.close()

        #expect(throws: ReactorError.self) { _ = try mic.openStream() }
        #expect(fake.streamCalls.isEmpty)
    }

    // MARK: - Writing

    @Test("audio reaches the library with its format")
    func audioReachesTheLibrary() throws {
        let fake = FakeLibrary()
        declaringSession(fake)
        let client = try makeClient(fake: fake)
        defer { client.close() }
        let stream = try client.track("mic").openStream()

        try stream.write([1, -1, 2, -2], sampleRate: 24000, channels: 2)
        try stream.write([3, 4], sampleRate: 24000)

        #expect(
            fake.streamCalls == [
                .open(track: "mic"),
                .writeAudio(
                    samples: [1, -1, 2, -2], samplesPerChannel: 2, sampleRate: 24000, channels: 2),
                .writeAudio(samples: [3, 4], samplesPerChannel: 2, sampleRate: 24000, channels: 1),
            ])
    }

    @Test("rates and channel counts beyond pushFrame's are left to the library")
    func audioRangeIsTheLibrarys() throws {
        let fake = FakeLibrary()
        declaringSession(fake)
        let client = try makeClient(fake: fake)
        defer { client.close() }
        let stream = try client.track("mic").openStream()

        // The core takes 8000 to 192000 Hz and 1 to 8 channels on a stream, and
        // answers anything else itself.
        try stream.write([1, 2, 3, 4, 5, 6], sampleRate: 96000, channels: 6)

        #expect(
            fake.streamCalls == [
                .open(track: "mic"),
                .writeAudio(
                    samples: [1, 2, 3, 4, 5, 6], samplesPerChannel: 1, sampleRate: 96000,
                    channels: 6),
            ])
    }

    @Test("a picture reaches the library with its length, size and capture time")
    func pictureReachesTheLibrary() throws {
        let fake = FakeLibrary()
        declaringSession(fake)
        let client = try makeClient(fake: fake)
        defer { client.close() }
        let stream = try client.track("camera").openStream()

        try stream.write(Data(repeating: 0x40, count: 16), width: 2, height: 2, captureTimeUs: 42)
        try stream.write(Data([9, 8, 7, 255]), width: 1, height: 1)
        try stream.write(Data([1, 2, 3, 4, 5, 6]), format: .rgb, width: 2, height: 1)

        #expect(
            fake.streamCalls == [
                .open(track: "camera"),
                .writeVideo(
                    bytes: [UInt8](repeating: 0x40, count: 16), length: 16, width: 2, height: 2,
                    captureTimeUs: 42),
                .writeVideo(
                    bytes: [9, 8, 7, 255], length: 4, width: 1, height: 1, captureTimeUs: nil),
                .writeVideo(
                    bytes: [3, 2, 1, 255, 6, 5, 4, 255], length: 8, width: 2, height: 1,
                    captureTimeUs: nil),
            ])
    }

    @Test("a write of the other kind is refused, naming the one the track takes")
    func wrongKindIsRefused() throws {
        let fake = FakeLibrary()
        declaringSession(fake)
        let client = try makeClient(fake: fake)
        defer { client.close() }
        let audio = try client.track("mic").openStream()
        let video = try client.track("camera").openStream()

        do {
            try audio.write(Data(repeating: 0, count: 16), width: 2, height: 2)
            Issue.record("expected a throw")
        } catch let error as ReactorError {
            #expect(error.code == .invalidState)
            #expect(error.message.contains("write(_:sampleRate:channels:)"))
        }
        do {
            try video.write([1, 2], sampleRate: 24000)
            Issue.record("expected a throw")
        } catch let error as ReactorError {
            #expect(error.code == .invalidState)
            #expect(error.message.contains("write(_:width:height:captureTimeUs:)"))
        }
        #expect(fake.streamCalls == [.open(track: "mic"), .open(track: "camera")])
    }

    @Test("a BGRA byte count other than width * height * 4 is refused, naming both")
    func wrongByteCountIsRefused() throws {
        let fake = FakeLibrary()
        declaringSession(fake)
        let client = try makeClient(fake: fake)
        defer { client.close() }
        let stream = try client.track("camera").openStream()

        for count in [8, 20] {
            do {
                try stream.write(Data(repeating: 0, count: count), width: 2, height: 2)
                Issue.record("expected a throw for \(count) bytes")
            } catch let error as ReactorError {
                #expect(error.code == .badRequest)
                #expect(error.message.contains("\(count) bytes"))
                #expect(error.message.contains("16"))
            }
        }
        #expect(fake.streamCalls == [.open(track: "camera")])
    }

    @Test("samples that do not divide by the channel count are refused")
    func unevenSamplesAreRefused() throws {
        let fake = FakeLibrary()
        declaringSession(fake)
        let client = try makeClient(fake: fake)
        defer { client.close() }
        let stream = try client.track("mic").openStream()

        do {
            try stream.write([1, 2, 3], sampleRate: 24000, channels: 2)
            Issue.record("expected a throw")
        } catch let error as ReactorError {
            #expect(error.code == .badRequest)
        }
        #expect(fake.streamCalls == [.open(track: "mic")])
    }

    @Test("a refused stream throws streamRefused, and its error object is freed")
    func refusedStreamThrowsTyped() throws {
        let fake = FakeLibrary()
        declaringSession(fake)
        let client = try makeClient(fake: fake)
        defer { client.close() }
        let stream = try client.track("mic").openStream()
        fake.streamWriteFailure = refused

        do {
            try stream.write([0], sampleRate: 24000)
            Issue.record("expected a throw")
        } catch let error as ReactorError {
            #expect(error.code == .streamRefused)
            #expect(error.message.contains("stream-1"))
        }
        #expect(fake.freedStreamErrors == 1)
        #expect(fake.liveStreamErrors == 0)
    }

    // MARK: - Ending and releasing

    @Test("end reaches the library, and a failed end leaves the stream open")
    func endReachesTheLibrary() throws {
        let fake = FakeLibrary()
        declaringSession(fake)
        let client = try makeClient(fake: fake)
        defer { client.close() }
        let stream = try client.track("mic").openStream()
        try stream.write([0], sampleRate: 24000)

        fake.streamEndFailure = #"{"code":"DISCONNECTED","message":"not ready"}"#
        do {
            try stream.end()
            Issue.record("expected a throw")
        } catch let error as ReactorError {
            #expect(error.code == .disconnected)
        }
        #expect(!stream.isClosed)
        #expect(fake.freedStreamErrors == 1)

        fake.streamEndFailure = nil
        try stream.end()

        #expect(fake.streamCalls.map(\.name) == ["open", "audio", "end", "end"])
    }

    @Test("close frees the stream once, and every later call throws")
    func closeFreesOnce() throws {
        let fake = FakeLibrary()
        declaringSession(fake)
        let client = try makeClient(fake: fake)
        defer { client.close() }
        let stream = try client.track("mic").openStream()

        stream.close()
        stream.close()

        #expect(stream.isClosed)
        do {
            try stream.write([0], sampleRate: 24000)
            Issue.record("expected a throw")
        } catch let error as ReactorError {
            #expect(error.code == .invalidState)
            #expect(error.message.contains("closed"))
        }
        do {
            try stream.end()
            Issue.record("expected a throw")
        } catch let error as ReactorError {
            #expect(error.code == .invalidState)
        }
        #expect(fake.streamCalls == [.open(track: "mic"), .free])
    }

    @Test("a stream nobody holds is freed")
    func releasedStreamIsFreed() throws {
        let fake = FakeLibrary()
        declaringSession(fake)
        let client = try makeClient(fake: fake)
        defer { client.close() }

        do {
            let stream = try client.track("mic").openStream()
            #expect(stream.id == "stream-1")
        }

        #expect(fake.streamCalls == [.open(track: "mic"), .free])
    }

    @Test("a stream is still freed after its client closed")
    func streamOutlivesItsClient() throws {
        let fake = FakeLibrary()
        declaringSession(fake)
        let client = try makeClient(fake: fake)
        let stream = try client.track("mic").openStream()

        // The core's stream holds no strong reference to the client, so freeing
        // it after reactor_destroy is safe, and must still happen.
        client.close()
        stream.close()

        #expect(fake.destroyCount == 1)
        #expect(fake.streamCalls == [.open(track: "mic"), .free])
    }
}

extension FakeLibrary.StreamCall {

    /// The call without its arguments, for tests about order.
    var name: String {
        switch self {
        case .open: "open"
        case .writeAudio: "audio"
        case .writeVideo: "video"
        case .end: "end"
        case .free: "free"
        }
    }
}
