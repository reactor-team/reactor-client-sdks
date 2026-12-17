import CReactorFFI
import Foundation

@testable import Reactor

/// A fake `libreactor_ffi`, and the reason ``FFI`` is a table of closures.
///
/// It records what the SDK asked for and can fire the library's callbacks on
/// demand, which is the only way to cover teardown and the refusal table without
/// a live session, a network and a GPU.
///
/// ## The handle is fabricated, and that is only safe because of the table
///
/// `handle` is an allocation this class owns, not a client the library made. It
/// must never reach the real `reactor_destroy`, which would dereference it as a
/// live pointer — a segfault in an unrelated test, or after the run passes,
/// depending on when it happens. The Python suite needs a conftest guard for
/// exactly this; here it is structural instead, because a `Reactor` calls only
/// the table it was given, and a `Reactor` built with this fake can only ever
/// reach this fake's `destroy`.
final class FakeLibrary: @unchecked Sendable {

    /// What the SDK passed to `reactor_create_with_adm`.
    /// What the fake was asked to do, in order — enough to tell whether a
    /// `reactor_destroy` overtook a call that was still inside the ABI.
    enum Event: Equatable {
        case statusEntered
        case statusReturned
        case downloadEntered
        case downloadReturned
        case encodedPushEntered
        case encodedPushReturned
        case tracksEntered
        case tracksReturned
        case destroyed
    }

    struct CreateCall {
        var apiURL: String?
        var model: String?
        var jwt: String?
        var local: Int32
        var autoResumeTracks: Int32
        var admMode: Int32
        var sdkVersion: String?
        var sdkType: String?
    }

    private struct State {
        var createCalls: [CreateCall] = []
        var callbacks: ReactorCallbacks?
        var destroyCount = 0
        /// Set when `destroy` answered 0, which is the library promising that no
        /// callback will start afterwards.
        var quiesced = false
        var freedStrings = 0
        var connectCalls = 0
        var disconnectCalls = 0
        var reconnectCalls = 0
        var status = "disconnected"
        var sessionID: String?
        var tracksJSON = "[]"
        var pausedJSON = "[]"
        var publishCalls: [String] = []
        var unpublishCalls: [String] = []
        var pauseCalls: [String] = []
        var resumeCalls: [String] = []
        var pushedFrames: [PushedFrame] = []
        var pushedAudio: [PushedAudio] = []
        var framesDelivered = 0
        var commandCalls: [CommandCall] = []
        var schemaCalls = 0
        var statsCalls = 0
        var uploadFileCalls: [String] = []
        var uploadBytesCalls: [UploadBytesCall] = []
        var jwtCalls: [JWTCall] = []
        var clipCalls: [Double] = []
        var recordingCalls = 0
        var downloadCalls: [DownloadCall] = []
        var lastDownload:
            (
                progress: reactor_progress_fn?, completion: reactor_completion_fn,
                userdata: UnsafeMutableRawPointer
            )?
        var lastCompletion: (fn: reactor_completion_fn, userdata: UnsafeMutableRawPointer)?
        weak var lastUserdataObject: AnyObject?
        var events: [Event] = []
        var whileReadingStatus: (@Sendable () -> Void)?
        var whilePushingEncoded: (@Sendable () -> Void)?
        var whileReadingTracks: (@Sendable () -> Void)?
        var whileStartingDownload: (@Sendable () -> Void)?
        var createOptionsCalls: [CreateOptionsCall] = []
        var stepCalls: [StepCall] = []
        var lastStepCompletion: (fn: reactor_step_completion_fn, userdata: UnsafeMutableRawPointer)?
        var clearStepInputsCalls = 0
        var codecPreferenceCalls: [CodecPreferenceCall] = []
        var stepFrameEncodingsJSON = "{}"
        var freedStepResults = 0
        var pushedEncoded: [PushedEncodedFrame] = []
        /// Every push, raw or encoded, as `"<kind>:<track>"`, in the order the
        /// SDK made them.
        var pushLog: [String] = []
        var streamCalls: [StreamCall] = []
        /// The error objects the stream functions handed out and the SDK has
        /// not yet freed.
        var liveStreamErrors: Set<UnsafeMutableRawPointer> = []
        var freedStreamErrors = 0
    }

    private let state = Locked(State())

    /// A pointer that is unique and dereferenceable but is not a client.
    private let handle = UnsafeMutableRawPointer.allocate(byteCount: 1, alignment: 1)

    /// The one stream `reactor_open_stream` hands out, likewise not a stream.
    private let streamHandle = UnsafeMutableRawPointer.allocate(byteCount: 1, alignment: 1)

    /// What `reactor_input_stream_id` answers: borrowed from the stream, so it
    /// lives as long as this fake.
    private let streamID = strdup("stream-1")

    /// What the SDK asked of a stream, in order.
    enum StreamCall: Equatable {
        case open(track: String?)
        case writeAudio(
            samples: [Int16], samplesPerChannel: UInt32, sampleRate: UInt32, channels: UInt32)
        /// `captureTimeUs` is `nil` when the write carried no capture time at all.
        case writeVideo(
            bytes: [UInt8], length: Int, width: UInt32, height: UInt32, captureTimeUs: Int64?)
        case end
        case free
    }

    /// What the SDK handed `reactor_push_video_frame_timed`.
    struct PushedFrame {
        var track: String?
        var width: UInt32
        var height: UInt32
        var firstByte: UInt8?
        var byteCount: Int
        var userData: String?
        /// `nil` when the push carried no capture time at all.
        var captureTimeUs: Int64?
        var bindingMs: Double
        var generation: UInt64
        /// The `width * height * 4` BGRA bytes the push handed over.
        var bytes: [UInt8] = []
    }

    /// What the SDK handed `reactor_push_step_encoded_video_frame`.
    struct PushedEncodedFrame: Equatable {
        var track: String?
        var encoding: Int32
        var data: [UInt8]
        var width: UInt32
        var height: UInt32
        var userData: [UInt8]?
        /// `nil` when the push carried no capture time at all.
        var captureTimeUs: Int64?
    }

    /// What the SDK handed `reactor_push_audio_frame`.
    struct PushedAudio {
        var track: String?
        var samples: [Int16]
        var samplesPerChannel: UInt32
        var sampleRate: UInt32
        var channels: UInt32
    }

    /// What the SDK handed `reactor_send_command`.
    struct CommandCall {
        var name: String?
        var argsJSON: String?
        var uploadsJSON: String?
    }

    /// What the SDK handed `reactor_upload_bytes`.
    struct UploadBytesCall {
        var length: Int
        var firstByte: UInt8?
        var name: String?
        var mimeType: String?
    }

    /// What the SDK handed `reactor_download_clip`.
    struct DownloadCall {
        var playlistURL: String?
        var jwt: String?
        var outPath: String?
        var predictedReadyAtMS: Double
        var readyTimeoutSeconds: Double
        var local: Int32
    }

    /// What the SDK handed `reactor_create_with_options`.
    struct CreateOptionsCall {
        var apiURL: String?
        var model: String?
        var jwt: String?
        var optionsJSON: String?

        /// The options, parsed — so a test asserts on values rather than on
        /// how an encoder happened to order the keys.
        var options: [String: Any] {
            guard let data = optionsJSON?.data(using: .utf8),
                let object = try? JSONSerialization.jsonObject(with: data) as? [String: Any]
            else { return [:] }
            return object
        }
    }

    /// What the SDK handed `reactor_step`.
    struct StepCall {
        var stateJSON: String?
        var commandsJSON: String?
    }

    /// What the SDK handed `reactor_set_codec_preference`.
    struct CodecPreferenceCall: Equatable {
        var track: String?
        var codecsJSON: String?
    }

    /// What the SDK handed `reactor_fetch_jwt`.
    struct JWTCall {
        var apiURL: String?
        var apiKey: String?
        var optionsJSON: String?
        var local: Int32
    }

    /// What `reactor_destroy` answers: 0 (quiesced) or -1 (a callback is still
    /// running and the pointers must be kept alive).
    var destroyResult: Int32 = 0

    /// A JSON error object `reactor_unpublish_track` should answer with, or nil
    /// for success.
    var unpublishFailure: String?

    /// A JSON error object `reactor_set_codec_preference` should answer with,
    /// or nil for success.
    var codecPreferenceFailure: String?

    /// Which ABI version the fake library claims to speak.
    var abiVersion: UInt32 = ABI.compiledAgainst

    /// A JSON error object `reactor_create_with_options` should refuse with, or
    /// nil to create.
    var createOptionsFailure: String?

    /// A JSON error object `reactor_open_stream` should refuse with, or nil to
    /// open.
    var openStreamFailure: String?

    /// A JSON error object both stream writes should answer with, or nil for
    /// success.
    var streamWriteFailure: String?

    /// A JSON error object `reactor_input_stream_end` should answer with, or
    /// nil for success.
    var streamEndFailure: String?

    deinit {
        handle.deallocate()
        streamHandle.deallocate()
        free(streamID)
    }

    // MARK: - What the tests read

    var createCalls: [CreateCall] { state.withLock { $0.createCalls } }

    /// Whether the library would still call back.
    ///
    /// False once `destroy` has answered 0. The header is explicit that no
    /// callback starts after that, and the SDK releases the context it would be
    /// reached through — so a fake that fires anyway does not test resilience,
    /// it tests undefined behaviour. It crashes in `swift_weakLoadStrong`, and
    /// only sometimes: reading freed memory usually succeeds, so this shows up
    /// as an unrelated suite segfaulting once every few runs.
    ///
    /// On `-1` this stays true, because that is the case where the pointers must
    /// stay alive: a callback *is* still in flight.
    private var canFireCallbacks: Bool { !state.withLock { $0.quiesced } }

    /// What the fake was asked to do, in order.
    var events: [Event] { state.withLock { $0.events } }

    /// Run this inside `reactor_status`, before it returns.
    var whileReadingStatus: (@Sendable () -> Void)? {
        get { state.withLock { $0.whileReadingStatus } }
        set { state.withLock { $0.whileReadingStatus = newValue } }
    }

    /// Run inside the next `reactor_push_step_encoded_video_frame`, once, between
    /// its `encodedPushEntered` and `encodedPushReturned` events.
    var whilePushingEncoded: (@Sendable () -> Void)? {
        get { state.withLock { $0.whilePushingEncoded } }
        set { state.withLock { $0.whilePushingEncoded = newValue } }
    }

    /// Run inside the next `reactor_tracks`, once, between its `tracksEntered`
    /// and `tracksReturned` events.
    var whileReadingTracks: (@Sendable () -> Void)? {
        get { state.withLock { $0.whileReadingTracks } }
        set { state.withLock { $0.whileReadingTracks = newValue } }
    }

    /// Run this inside `reactor_download_clip`, before it returns.
    var whileStartingDownload: (@Sendable () -> Void)? {
        get { state.withLock { $0.whileStartingDownload } }
        set { state.withLock { $0.whileStartingDownload = newValue } }
    }

    /// Whether the object the SDK passed as the last `userdata` is still alive.
    var lastUserdataIsAlive: Bool { state.withLock { $0.lastUserdataObject != nil } }
    var destroyCount: Int { state.withLock { $0.destroyCount } }
    var freedStrings: Int { state.withLock { $0.freedStrings } }
    var connectCalls: Int { state.withLock { $0.connectCalls } }
    var disconnectCalls: Int { state.withLock { $0.disconnectCalls } }
    var reconnectCalls: Int { state.withLock { $0.reconnectCalls } }
    var publishCalls: [String] { state.withLock { $0.publishCalls } }
    var unpublishCalls: [String] { state.withLock { $0.unpublishCalls } }
    var pauseCalls: [String] { state.withLock { $0.pauseCalls } }
    var resumeCalls: [String] { state.withLock { $0.resumeCalls } }
    var pushedFrames: [PushedFrame] { state.withLock { $0.pushedFrames } }
    /// How many video frames the SDK marked as handed to the app.
    var framesDelivered: Int { state.withLock { $0.framesDelivered } }
    var pushedAudio: [PushedAudio] { state.withLock { $0.pushedAudio } }
    var commandCalls: [CommandCall] { state.withLock { $0.commandCalls } }
    var schemaCalls: Int { state.withLock { $0.schemaCalls } }
    var statsCalls: Int { state.withLock { $0.statsCalls } }
    var uploadFileCalls: [String] { state.withLock { $0.uploadFileCalls } }
    var uploadBytesCalls: [UploadBytesCall] { state.withLock { $0.uploadBytesCalls } }
    var jwtCalls: [JWTCall] { state.withLock { $0.jwtCalls } }
    var clipCalls: [Double] { state.withLock { $0.clipCalls } }
    var recordingCalls: Int { state.withLock { $0.recordingCalls } }
    var downloadCalls: [DownloadCall] { state.withLock { $0.downloadCalls } }
    var hasPendingDownload: Bool { state.withLock { $0.lastDownload != nil } }
    var createOptionsCalls: [CreateOptionsCall] { state.withLock { $0.createOptionsCalls } }
    var stepCalls: [StepCall] { state.withLock { $0.stepCalls } }
    var clearStepInputsCalls: Int { state.withLock { $0.clearStepInputsCalls } }
    var codecPreferenceCalls: [CodecPreferenceCall] {
        state.withLock { $0.codecPreferenceCalls }
    }

    /// What `reactor_step_frame_encodings` answers.
    func setStepFrameEncodings(_ json: String) {
        state.withLock { $0.stepFrameEncodingsJSON = json }
    }
    var pushedEncoded: [PushedEncodedFrame] { state.withLock { $0.pushedEncoded } }
    var pushLog: [String] { state.withLock { $0.pushLog } }
    /// Every stream call, in the order the SDK made them.
    var streamCalls: [StreamCall] { state.withLock { $0.streamCalls } }
    /// Stream error objects the SDK has freed, counted apart from every other
    /// string so a test can tell its own error's free from a track read's.
    var freedStreamErrors: Int { state.withLock { $0.freedStreamErrors } }
    /// Stream error objects handed out and not yet freed.
    var liveStreamErrors: Int { state.withLock { $0.liveStreamErrors.count } }
    /// How many results `reactor_step_result_free` released.
    var freedStepResults: Int { state.withLock { $0.freedStepResults } }
    /// Whether a step is waiting on a completion the fake has not fired.
    var hasPendingStep: Bool { state.withLock { $0.lastStepCompletion != nil } }

    /// Answer the step in flight, handing over `result` the way the library
    /// does: owned by the callee, to be released through
    /// `reactor_step_result_free`.
    ///
    /// Deliberately usable after a `-1` destroy, like the library itself.
    func completeLastStep(ok: Bool, result: FakeStepResult? = nil, error: String? = nil) {
        guard
            let call = state.withLock({
                state -> (fn: reactor_step_completion_fn, userdata: UnsafeMutableRawPointer)? in
                defer { state.lastStepCompletion = nil }
                return state.lastStepCompletion
            })
        else { return }
        let pointer = result.map { OpaquePointer(Unmanaged.passRetained($0).toOpaque()) }
        withOptionalCString(error) { errorPointer in
            call.fn(ok ? 1 : 0, pointer, errorPointer, call.userdata)
        }
    }

    /// Report progress on the download in flight, as the library's own download
    /// thread would.
    func reportDownloadProgress(done: UInt32, total: UInt32) {
        guard let call = state.withLock({ $0.lastDownload }), let progress = call.progress else {
            return
        }
        progress(done, total, call.userdata)
    }

    /// Answer the download in flight.
    ///
    /// Deliberately usable *after* the client is gone: this call is the one the
    /// header says outlives the handle, and a fake that could not do that could
    /// not test the shape that matters.
    func completeDownload(ok: Bool, result: String? = nil, error: String? = nil) {
        guard
            let call = state.withLock({
                state -> (
                    progress: reactor_progress_fn?, completion: reactor_completion_fn,
                    userdata: UnsafeMutableRawPointer
                )? in
                defer { state.lastDownload = nil }
                return state.lastDownload
            })
        else { return }
        withOptionalCString(result) { resultPointer in
            withOptionalCString(error) { errorPointer in
                call.completion(ok ? 1 : 0, resultPointer, errorPointer, call.userdata)
            }
        }
    }

    /// Whether an operation is waiting on a completion the fake has not fired.
    var hasPendingCompletion: Bool { state.withLock { $0.lastCompletion != nil } }

    // MARK: - What the tests drive

    func setStatus(_ status: String) {
        state.withLock { $0.status = status }
    }

    func setSessionID(_ sessionID: String?) {
        state.withLock { $0.sessionID = sessionID }
    }

    /// Declare tracks, in the order given — which is the order the SDK must keep.
    func setTracks(_ tracks: [(name: String, kind: String, direction: String)]) {
        let entries = tracks.map {
            #"{"name":"\#($0.name)","kind":"\#($0.kind)","direction":"\#($0.direction)"}"#
        }
        state.withLock { $0.tracksJSON = "[" + entries.joined(separator: ",") + "]" }
    }

    /// Hand back a declaration list the SDK has to cope with rather than parse.
    func setRawTracksJSON(_ json: String) {
        state.withLock { $0.tracksJSON = json }
    }

    func setPausedTracks(_ names: [String]) {
        let quoted = names.map { "\"\($0)\"" }.joined(separator: ",")
        state.withLock { $0.pausedJSON = "[" + quoted + "]" }
    }

    /// Fire `on_track`, the way the library reports a media id arriving.
    func fireTrack(name: String, mid: String?) {
        guard canFireCallbacks else { return }
        guard let callbacks = state.withLock({ $0.callbacks }), let onTrack = callbacks.on_track
        else { return }
        name.withCString { namePointer in
            withOptionalCString(mid) { midPointer in
                onTrack(namePointer, midPointer, callbacks.userdata)
            }
        }
    }

    /// Fire `on_message`, the way the library reports a model message.
    func fireMessage(_ payload: String, runtime: Bool = false) {
        guard canFireCallbacks else { return }
        guard let callbacks = state.withLock({ $0.callbacks }) else { return }
        let handler = runtime ? callbacks.on_runtime_message : callbacks.on_message
        guard let handler else { return }
        payload.withCString { handler($0, callbacks.userdata) }
    }

    /// Fire `on_frame` on the calling thread, as the library's delivery thread
    /// would — the SDK must run handlers right here rather than queueing them.
    func fireFrame(
        track: String,
        width: UInt32 = 2,
        height: UInt32 = 2,
        frameID: UInt64 = 0,
        captureTimeUs: UInt64 = 0,
        userData: [UInt8]? = nil,
        fill: UInt8 = 0xAB
    ) {
        guard canFireCallbacks else { return }
        guard let callbacks = state.withLock({ $0.callbacks }), let onFrame = callbacks.on_frame
        else { return }
        var pixels = [UInt8](repeating: fill, count: Int(width) * Int(height) * 4)
        track.withCString { namePointer in
            pixels.withUnsafeMutableBufferPointer { pixelBuffer in
                let base = pixelBuffer.baseAddress
                if var tag = userData {
                    tag.withUnsafeMutableBufferPointer { tagBuffer in
                        onFrame(
                            namePointer, base, width, height, frameID, captureTimeUs,
                            tagBuffer.baseAddress, UInt32(tagBuffer.count), callbacks.userdata)
                    }
                } else {
                    onFrame(
                        namePointer, base, width, height, frameID, captureTimeUs, nil, 0,
                        callbacks.userdata)
                }
            }
        }
    }

    /// Fire `on_audio` on the calling thread.
    func fireAudio(
        track: String,
        samples: [Int16] = [1, -1, 2, -2],
        sampleRate: UInt32 = 48000,
        channels: UInt32 = 1
    ) {
        guard canFireCallbacks else { return }
        guard let callbacks = state.withLock({ $0.callbacks }), let onAudio = callbacks.on_audio
        else { return }
        var buffer = samples
        track.withCString { namePointer in
            buffer.withUnsafeMutableBufferPointer { audioBuffer in
                onAudio(
                    namePointer, audioBuffer.baseAddress, UInt32(audioBuffer.count), sampleRate,
                    channels, callbacks.userdata)
            }
        }
    }

    /// Fire `on_status`, the way the library's control thread would.
    func fireStatus(_ status: String) {
        guard canFireCallbacks else { return }
        guard let callbacks = state.withLock({ $0.callbacks }),
            let onStatus = callbacks.on_status
        else { return }
        status.withCString { onStatus($0, callbacks.userdata) }
    }

    /// Fire `on_error` with a payload, the way the library's control thread would.
    func fireError(_ payload: String) {
        guard canFireCallbacks else { return }
        guard let callbacks = state.withLock({ $0.callbacks }),
            let onError = callbacks.on_error
        else { return }
        payload.withCString { onError($0, callbacks.userdata) }
    }

    /// Answer the operation currently in flight.
    ///
    /// The library promises exactly one completion per call, so this consumes the
    /// recorded one — calling it twice fires nothing the second time, which is
    /// what the real library does and what the SDK is written against.
    func completeLastCall(ok: Bool, result: String? = "{}", error: String? = nil) {
        guard
            let call = state.withLock({
                state -> (fn: reactor_completion_fn, userdata: UnsafeMutableRawPointer)? in
                defer { state.lastCompletion = nil }
                return state.lastCompletion
            })
        else { return }

        withOptionalCString(result) { resultPointer in
            withOptionalCString(error) { errorPointer in
                call.fn(ok ? 1 : 0, resultPointer, errorPointer, call.userdata)
            }
        }
    }

    // MARK: - The table

    var table: FFI {
        FFI(
            abiVersion: { [self] in abiVersion },
            freeString: { [self] pointer in
                state.withLock { state in
                    state.freedStrings += 1
                    if let pointer,
                        state.liveStreamErrors.remove(UnsafeMutableRawPointer(pointer)) != nil
                    {
                        state.freedStreamErrors += 1
                    }
                }
                free(pointer)
            },
            fetchJWT: { [self] apiURL, apiKey, optionsJSON, local, completion, userdata in
                state.withLock {
                    $0.jwtCalls.append(
                        JWTCall(
                            apiURL: String(borrowing: apiURL),
                            apiKey: String(borrowing: apiKey),
                            optionsJSON: String(borrowing: optionsJSON),
                            local: local))
                }
                record(completion, userdata)
            },
            createWithADM: {
                [self]
                apiURL, model, jwt, local, autoResumeTracks, callbacks, admMode, sdkVersion,
                sdkType in
                state.withLock { state in
                    state.createCalls.append(
                        CreateCall(
                            apiURL: String(borrowing: apiURL),
                            model: String(borrowing: model),
                            jwt: String(borrowing: jwt),
                            local: local,
                            autoResumeTracks: autoResumeTracks,
                            admMode: admMode,
                            sdkVersion: String(borrowing: sdkVersion),
                            sdkType: String(borrowing: sdkType)))
                    state.callbacks = callbacks?.pointee
                }
                return OpaquePointer(handle)
            },
            createWithOptions: {
                [self] apiURL, model, jwt, callbacks, optionsJSON, errorOut in
                let failure = createOptionsFailure
                state.withLock { state in
                    state.createOptionsCalls.append(
                        CreateOptionsCall(
                            apiURL: String(borrowing: apiURL),
                            model: String(borrowing: model),
                            jwt: String(borrowing: jwt),
                            optionsJSON: String(borrowing: optionsJSON)))
                    if failure == nil {
                        state.callbacks = callbacks?.pointee
                    }
                }
                if let failure {
                    // Heap-allocated, for the SDK to free.
                    errorOut?.pointee = strdup(failure)
                    return nil
                }
                return OpaquePointer(handle)
            },
            destroy: { [self] _ in
                state.withLock {
                    $0.destroyCount += 1
                    $0.events.append(.destroyed)
                    // 0 means "no callback is running and none will start", which
                    // is exactly when the SDK releases its callback context. A
                    // fake that fired afterwards would be reading freed memory
                    // and testing nothing — see `canFireCallbacks`.
                    if destroyResult == 0 { $0.quiesced = true }
                }
                return destroyResult
            },
            connect: { [self] _, _, _, completion, userdata in
                state.withLock { $0.connectCalls += 1 }
                record(completion, userdata)
            },
            disconnect: { [self] _, completion, userdata in
                state.withLock { $0.disconnectCalls += 1 }
                record(completion, userdata)
            },
            reconnect: { [self] _, completion, userdata in
                state.withLock { $0.reconnectCalls += 1 }
                record(completion, userdata)
            },
            status: { [self] _ in
                let (hook, value) = state.withLock { state -> ((@Sendable () -> Void)?, String) in
                    state.events.append(.statusEntered)
                    return (state.whileReadingStatus, state.status)
                }
                // Widens the window a close() racing this read has to fit into.
                // Nothing here holds a lock while it runs, so a close() that is
                // allowed to overtake this read will.
                hook?()
                state.withLock { $0.events.append(.statusReturned) }
                // A static string, as the header promises: allocated once and
                // never freed, so the SDK freeing it would be a heap corruption
                // this fake would not survive either.
                return staticStatus(value)
            },
            sessionID: { [self] _ in
                guard let sessionID = state.withLock({ $0.sessionID }) else { return nil }
                // Heap-allocated, for the SDK to free — the free path is only
                // exercised if the fake really allocates.
                return strdup(sessionID)
            },
            tracks: { [self] _ in
                let hook = state.withLock { state -> (@Sendable () -> Void)? in
                    state.events.append(.tracksEntered)
                    defer { state.whileReadingTracks = nil }
                    return state.whileReadingTracks
                }
                hook?()
                return state.withLock { state in
                    state.events.append(.tracksReturned)
                    return strdup(state.tracksJSON)
                }
            },
            pausedTracks: { [self] _ in strdup(state.withLock { $0.pausedJSON }) },
            publishTrack: { [self] _, name, completion, userdata in
                state.withLock { $0.publishCalls.append(String(borrowing: name) ?? "") }
                record(completion, userdata)
            },
            unpublishTrack: { [self] _, name in
                state.withLock { $0.unpublishCalls.append(String(borrowing: name) ?? "") }
                guard let failure = unpublishFailure else { return nil }
                // Heap-allocated on failure, for the SDK to free.
                return strdup(failure)
            },
            pauseTrack: { [self] _, name, completion, userdata in
                state.withLock { $0.pauseCalls.append(String(borrowing: name) ?? "") }
                record(completion, userdata)
            },
            resumeTrack: { [self] _, name, completion, userdata in
                state.withLock { $0.resumeCalls.append(String(borrowing: name) ?? "") }
                record(completion, userdata)
            },
            pushVideoFrame: {
                [self]
                _, track, pixels, width, height, userData, userDataLen, at,
                bindingMs, generation in
                let byteCount = Int(width) * Int(height) * 4
                let tag = userData.flatMap { pointer -> String? in
                    guard userDataLen > 0 else { return nil }
                    let buffer = UnsafeBufferPointer(start: pointer, count: Int(userDataLen))
                    return String(decoding: buffer, as: UTF8.self)
                }
                state.withLock {
                    $0.pushedFrames.append(
                        PushedFrame(
                            track: String(borrowing: track),
                            width: width,
                            height: height,
                            firstByte: pixels?.pointee,
                            byteCount: byteCount,
                            userData: tag,
                            captureTimeUs: at,
                            bindingMs: bindingMs,
                            generation: generation,
                            bytes: pixels.map {
                                Array(UnsafeBufferPointer(start: $0, count: byteCount))
                            }
                                ?? []))
                    $0.pushLog.append("video:\(String(borrowing: track) ?? "")")
                }
            },
            pushBegin: { _ in 7 },
            frameDelivered: { [self] in state.withLock { $0.framesDelivered += 1 } },
            pushAudioFrame: { [self] _, track, samples, perChannel, sampleRate, channels in
                let count = Int(perChannel) * Int(channels)
                let values = samples.map { Array(UnsafeBufferPointer(start: $0, count: count)) }
                state.withLock {
                    $0.pushedAudio.append(
                        PushedAudio(
                            track: String(borrowing: track),
                            samples: values ?? [],
                            samplesPerChannel: perChannel,
                            sampleRate: sampleRate,
                            channels: channels))
                    $0.pushLog.append("audio:\(String(borrowing: track) ?? "")")
                }
            },
            timeMicros: { 1_234_000 },
            sendCommand: { [self] _, name, argsJSON, uploadsJSON, completion, userdata in
                state.withLock {
                    $0.commandCalls.append(
                        CommandCall(
                            name: String(borrowing: name),
                            argsJSON: String(borrowing: argsJSON),
                            uploadsJSON: String(borrowing: uploadsJSON)))
                }
                record(completion, userdata)
            },
            requestSchema: { [self] _, completion, userdata in
                state.withLock { $0.schemaCalls += 1 }
                record(completion, userdata)
            },
            getStats: { [self] _, completion, userdata in
                state.withLock { $0.statsCalls += 1 }
                record(completion, userdata)
            },
            uploadFile: { [self] _, path, completion, userdata in
                state.withLock { $0.uploadFileCalls.append(String(borrowing: path) ?? "") }
                record(completion, userdata)
            },
            uploadBytes: { [self] _, data, length, name, mimeType, completion, userdata in
                state.withLock {
                    $0.uploadBytesCalls.append(
                        UploadBytesCall(
                            length: length,
                            firstByte: data?.pointee,
                            name: String(borrowing: name),
                            mimeType: String(borrowing: mimeType)))
                }
                record(completion, userdata)
            },
            requestClip: { [self] _, duration, completion, userdata in
                state.withLock { $0.clipCalls.append(duration) }
                record(completion, userdata)
            },
            requestRecording: { [self] _, completion, userdata in
                state.withLock { $0.recordingCalls += 1 }
                record(completion, userdata)
            },
            downloadClip: {
                [self]
                _, playlistURL, jwt, outPath, predicted, timeout, local, progress,
                completion, userdata in
                let hook = state.withLock { state -> (@Sendable () -> Void)? in
                    state.events.append(.downloadEntered)
                    state.downloadCalls.append(
                        DownloadCall(
                            playlistURL: String(borrowing: playlistURL),
                            jwt: String(borrowing: jwt),
                            outPath: String(borrowing: outPath),
                            predictedReadyAtMS: predicted,
                            readyTimeoutSeconds: timeout,
                            local: local))
                    if let completion, let userdata {
                        state.lastDownload = (progress, completion, userdata)
                    }
                    return state.whileStartingDownload
                }
                hook?()
                state.withLock { $0.events.append(.downloadReturned) }
            },
            step: { [self] _, stateJSON, commandsJSON, completion, userdata in
                recordStep(
                    StepCall(
                        stateJSON: String(borrowing: stateJSON),
                        commandsJSON: String(borrowing: commandsJSON)),
                    completion, userdata)
            },
            setCodecPreference: { [self] _, track, codecsJSON in
                state.withLock {
                    $0.codecPreferenceCalls.append(
                        CodecPreferenceCall(
                            track: String(borrowing: track),
                            codecsJSON: String(borrowing: codecsJSON)))
                }
                guard let failure = codecPreferenceFailure else { return nil }
                // Heap-allocated on failure, for the SDK to free.
                return strdup(failure)
            },
            stepFrameEncodings: { [self] _ in
                strdup(state.withLock { $0.stepFrameEncodingsJSON })
            },
            clearStepInputs: { [self] _ in state.withLock { $0.clearStepInputsCalls += 1 } },
            pushStepEncodedVideoFrame: {
                [self]
                _, track, encoding, data, length, width, height, userData, userDataLen, at in
                let hook = state.withLock { state -> (@Sendable () -> Void)? in
                    state.events.append(.encodedPushEntered)
                    defer { state.whilePushingEncoded = nil }
                    return state.whilePushingEncoded
                }
                hook?()
                state.withLock { $0.events.append(.encodedPushReturned) }
                let bytes = data.map { Array(UnsafeBufferPointer(start: $0, count: length)) }
                let tag = userData.flatMap { pointer -> [UInt8]? in
                    guard userDataLen > 0 else { return nil }
                    return Array(UnsafeBufferPointer(start: pointer, count: Int(userDataLen)))
                }
                let name = String(borrowing: track)
                state.withLock {
                    $0.pushedEncoded.append(
                        PushedEncodedFrame(
                            track: name, encoding: encoding, data: bytes ?? [], width: width,
                            height: height, userData: tag, captureTimeUs: at))
                    $0.pushLog.append("encoded:\(name ?? "")")
                }
            },
            stepResultStep: { FakeStepResult.from($0)?.step ?? 0 },
            stepResultElapsed: { FakeStepResult.from($0)?.elapsed ?? 0 },
            stepResultError: { FakeStepResult.from($0)?.error.map { UnsafePointer($0) } },
            stepResultData: { result, length in
                let found = FakeStepResult.from(result)
                length?.pointee = found?.dataCount ?? 0
                return found?.data.map { UnsafePointer($0) }
            },
            stepResultFileCount: { UInt32(FakeStepResult.from($0)?.files.count ?? 0) },
            stepResultFileName: {
                FakeStepResult.from($0)?.file($1).map { UnsafePointer($0.name) }
            },
            stepResultFileContentType: {
                FakeStepResult.from($0)?.file($1).map { UnsafePointer($0.contentType) }
            },
            stepResultFileSize: { FakeStepResult.from($0)?.file($1)?.size ?? 0 },
            stepResultTrackCount: { UInt32(FakeStepResult.from($0)?.tracks.count ?? 0) },
            stepResultTrackName: {
                FakeStepResult.from($0)?.track($1).map { UnsafePointer($0.name) }
            },
            stepResultTrackKind: {
                FakeStepResult.from($0)?.track($1).map { UnsafePointer($0.kind) }
            },
            stepResultTrackRate: { FakeStepResult.from($0)?.track($1)?.rate ?? 0 },
            stepResultFrameCount: { UInt32(FakeStepResult.from($0)?.track($1)?.frames.count ?? 0) },
            stepResultFrameEncoding: {
                FakeStepResult.from($0)?.frame($1, $2).map { UnsafePointer($0.encoding) }
            },
            stepResultFrameDtype: {
                FakeStepResult.from($0)?.frame($1, $2).map { UnsafePointer($0.dtype) }
            },
            stepResultFrameShape: { result, track, frame, ndim in
                let found = FakeStepResult.from(result)?.frame(track, frame)
                ndim?.pointee = UInt32(found?.ndim ?? 0)
                return found.map { UnsafePointer($0.shape) }
            },
            stepResultFrameData: { result, track, frame, length in
                let found = FakeStepResult.from(result)?.frame(track, frame)
                length?.pointee = found?.dataCount ?? 0
                return found.map { UnsafePointer($0.data) }
            },
            stepResultFrameMetadata: { result, track, frame, length in
                let found = FakeStepResult.from(result)?.frame(track, frame)
                length?.pointee = found?.metadataCount ?? 0
                return found?.metadata.map { UnsafePointer($0) }
            },
            stepResultFrameCaptureTimeUs: { result, track, frame, out in
                guard let time = FakeStepResult.from(result)?.frame(track, frame)?.captureTimeUs
                else { return 0 }
                out?.pointee = time
                return 1
            },
            stepResultFree: { [self] result in
                guard let result else { return }
                state.withLock { $0.freedStepResults += 1 }
                Unmanaged<FakeStepResult>.fromOpaque(UnsafeRawPointer(result)).release()
            },
            openStream: { [self] _, track, errorOut in
                state.withLock { $0.streamCalls.append(.open(track: String(borrowing: track))) }
                if let failure = openStreamFailure {
                    errorOut?.pointee = streamError(failure)
                    return nil
                }
                return OpaquePointer(streamHandle)
            },
            inputStreamID: { [self] stream in
                stream == OpaquePointer(streamHandle) ? streamID.map { UnsafePointer($0) } : nil
            },
            inputStreamWriteAudio: {
                [self] _, samples, perChannel, sampleRate, channels in
                let count = Int(perChannel) * Int(channels)
                let values = samples.map { Array(UnsafeBufferPointer(start: $0, count: count)) }
                state.withLock {
                    $0.streamCalls.append(
                        .writeAudio(
                            samples: values ?? [], samplesPerChannel: perChannel,
                            sampleRate: sampleRate, channels: channels))
                }
                return streamError(streamWriteFailure)
            },
            inputStreamWriteVideo: {
                [self] _, pixels, length, width, height, at in
                let bytes = pixels.map { Array(UnsafeBufferPointer(start: $0, count: length)) }
                state.withLock {
                    $0.streamCalls.append(
                        .writeVideo(
                            bytes: bytes ?? [], length: length, width: width, height: height,
                            captureTimeUs: at))
                }
                return streamError(streamWriteFailure)
            },
            inputStreamEnd: { [self] _ in
                state.withLock { $0.streamCalls.append(.end) }
                return streamError(streamEndFailure)
            },
            inputStreamFree: { [self] _ in
                state.withLock { $0.streamCalls.append(.free) }
            }
        )
    }

    /// A stream's error object: heap-allocated, for the SDK to free, and
    /// remembered so ``freedStreamErrors`` counts its free. `nil` in is success.
    private func streamError(_ json: String?) -> UnsafeMutablePointer<CChar>? {
        guard let json, let copy = strdup(json) else { return nil }
        state.withLock { $0.liveStreamErrors.insert(UnsafeMutableRawPointer(copy)) }
        return copy
    }

    private func recordStep(
        _ call: StepCall, _ completion: reactor_step_completion_fn?,
        _ userdata: UnsafeMutableRawPointer?
    ) {
        state.withLock { $0.stepCalls.append(call) }
        guard let completion, let userdata else { return }
        let object = Unmanaged<AnyObject>.fromOpaque(userdata).takeUnretainedValue()
        state.withLock {
            $0.lastStepCompletion = (completion, userdata)
            $0.lastUserdataObject = object
        }
    }

    private func record(_ completion: reactor_completion_fn?, _ userdata: UnsafeMutableRawPointer?)
    {
        guard let completion, let userdata else { return }
        // Held weakly, so a test can tell whether the SDK ever balanced the
        // `passRetained` it made for this call. A strong reference here would
        // hide exactly the leak it is meant to expose.
        let object = Unmanaged<AnyObject>.fromOpaque(userdata).takeUnretainedValue()
        state.withLock {
            $0.lastCompletion = (completion, userdata)
            $0.lastUserdataObject = object
        }
    }
}

/// The status strings, allocated once each, mimicking the library's statics.
private let staticStatusStorage = Locked<[String: UnsafePointer<CChar>]>([:])

private func staticStatus(_ value: String) -> UnsafePointer<CChar> {
    staticStatusStorage.withLock { storage in
        if let existing = storage[value] { return existing }
        guard let copy = strdup(value) else { return emptyStaticString }
        let allocated = UnsafePointer(copy)
        // Never freed, deliberately: these stand in for the library's static
        // strings, and the SDK must never free one.
        storage[value] = allocated
        return allocated
    }
}

/// An empty string with the same never-freed lifetime, for the allocation
/// failure that will not happen but has to typecheck.
nonisolated(unsafe) private let emptyStaticString: UnsafePointer<CChar> = {
    let buffer = UnsafeMutablePointer<CChar>.allocate(capacity: 1)
    buffer.pointee = 0
    return UnsafePointer(buffer)
}()

func withOptionalCString<Result>(
    _ value: String?,
    _ body: (UnsafePointer<CChar>?) -> Result
) -> Result {
    guard let value else { return body(nil) }
    return value.withCString(body)
}
