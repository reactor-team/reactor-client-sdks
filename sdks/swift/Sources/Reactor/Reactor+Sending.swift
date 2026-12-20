import CReactorFFI
import Foundation

extension Reactor {

    /// The engine's monotonic clock, in microseconds — the epoch a capture time
    /// is read in.
    ///
    /// Read it **once per unit of produced media** and stamp every track with
    /// that one value: tracks are synchronised by sharing a capture time, not by
    /// reaching the encoder at the same moment.
    ///
    /// It counts from the first time the process reads it, starting at about one
    /// hour, so it does not reveal the device's uptime. Only the difference
    /// between two readings taken in one process means anything.
    ///
    /// Unrelated to `time(2)`'s epoch and to host time: neither a UNIX timestamp
    /// nor `CACurrentMediaTime()` is a substitute.
    public static func timeMicros() -> Int64 {
        FFI.system.timeMicros()
    }

    // MARK: - Publishing state, which only this binding knows

    /// What this client believes about a track's send slot.
    func publishState(of name: String) -> PublishState {
        state.withLock { $0.publishStates[name] ?? .unpublished }
    }

    func setPublishState(_ value: PublishState, for name: String) {
        state.withLock { $0.publishStates[name] = value }
    }

    /// The current publish generation, to be handed back to
    /// ``setPublishState(_:for:ifGeneration:)`` once an `await` returns.
    var publishGeneration: UInt64 {
        state.withLock { $0.publishGeneration }
    }

    /// Write a publish state, unless the session moved on while the caller was
    /// awaiting. Answers whether the write happened.
    ///
    /// A publish is an `await`: the library answers on its own thread and the
    /// awaiting task resumes later, so a transport drop can land in between.
    /// Written unconditionally, the resumed task put `.published` back over the
    /// state ``clearPublishStates()`` had just dropped — and the client then
    /// accepted pushes into a slot the new connection has no sender for, and
    /// dropped every one of them silently.
    @discardableResult
    func setPublishState(
        _ value: PublishState, for name: String, ifGeneration generation: UInt64
    ) -> Bool {
        state.withLock { state in
            guard state.publishGeneration == generation else { return false }
            state.publishStates[name] = value
            return true
        }
    }

    /// Forget every publish, because the session left `ready`.
    ///
    /// A reconnect resumes recvonly tracks and **nothing else**: a slot published
    /// before one is not published after it. Remembering otherwise is exactly the
    /// silent failure this SDK refuses — a caller pushing at 30fps into a slot
    /// with no sender behind it.
    func clearPublishStates() {
        let dropped: Int = state.withLock { state in
            let count = state.publishStates.count
            state.publishStates = [:]
            // Bumped even when nothing was published: a publish that has not yet
            // recorded anything is exactly the one that must not record it now.
            state.publishGeneration &+= 1
            return count
        }
        if dropped > 0 {
            Log.client.debug("status left ready; \(dropped) published track(s) forgotten")
        }
    }

    // MARK: - Pushing
    //
    // Each push is split in two: a `prepare` that makes every check and throws
    // on anything it refuses, and the closure it returns, which only calls into
    // the library. A single push runs both at once; a step's media prepares
    // every frame before it pushes the first, so a bad frame anywhere fails the
    // step with nothing pushed — the buffer can only be cleared whole, so a
    // half-pushed step could not be taken back.

    /// Push BGRA pixels into a sendonly video track.
    func push(
        track name: String,
        pixels: UnsafeRawBufferPointer,
        width: UInt32,
        height: UInt32,
        userData: UnsafeRawBufferPointer?,
        captureTimeUs: Int64?
    ) throws {
        // The frame's submit stage starts here, so this SDK's own checks count.
        let started = ContinuousClock.now
        try requireVideoPushable(
            track: name, byteCount: pixels.count, width: width, height: height)
        let checking = ContinuousClock.now - started
        try withLiveHandle(track: name, method: "pushFrame") { handle in
            pushVideo(
                handle, track: name, pixels: pixels, width: width, height: height,
                userData: userData, captureTimeUs: captureTimeUs, checking: checking)
        }
    }

    /// Run `push` with the live handle, under the barrier ``perform`` takes, so a
    /// `close()` either waits for it or has already made it throw: a push must
    /// never reach the library with a handle `close()` may have destroyed.
    func withLiveHandle(
        track name: String, method: String, _ push: (OpaquePointer) -> Void
    ) throws {
        let pushed = withHandle(else: false) { handle in
            push(handle)
            return true
        }
        guard pushed else {
            throw ReactorError(
                .invalidState, "the client is closed, so \(method) on '\(name)' cannot run.",
                operation: method)
        }
    }

    /// Check BGRA pixels for a sendonly video track, and answer the push that
    /// sends them, to be called with the live handle (see ``withLiveHandle``).
    func preparePush(
        track name: String,
        pixels: Data,
        width: UInt32,
        height: UInt32,
        userData: Data?,
        captureTimeUs: Int64?
    ) throws -> (OpaquePointer) -> Void {
        let started = ContinuousClock.now
        try requireVideoPushable(
            track: name, byteCount: pixels.count, width: width, height: height)
        let checking = ContinuousClock.now - started
        return { handle in
            pixels.withUnsafeBytes { pixelBytes in
                guard let userData else {
                    return self.pushVideo(
                        handle, track: name, pixels: pixelBytes, width: width, height: height,
                        userData: nil, captureTimeUs: captureTimeUs, checking: checking)
                }
                userData.withUnsafeBytes { tagBytes in
                    self.pushVideo(
                        handle, track: name, pixels: pixelBytes, width: width, height: height,
                        userData: tagBytes, captureTimeUs: captureTimeUs, checking: checking)
                }
            }
        }
    }

    /// Everything a BGRA push needs beyond ``requirePushable(track:kind:method:)``:
    /// a buffer that holds the frame it claims to.
    private func requireVideoPushable(
        track name: String, byteCount count: Int, width: UInt32, height: UInt32
    ) throws {
        try requirePushable(track: name, kind: .video, method: "pushFrame")

        // Checked rather than `Int(width) * Int(height) * 4`: both are UInt32 and
        // the caller picks them, so dimensions near UInt32.max overflow Int and
        // trap — turning a malformed frame into a process crash instead of the
        // refusal this guard exists to make.
        let pixelCount = Int(width).multipliedReportingOverflow(by: Int(height))
        let byteCount =
            pixelCount.overflow
            ? (partialValue: 0, overflow: true)
            : pixelCount.partialValue.multipliedReportingOverflow(by: 4)

        guard !byteCount.overflow else {
            throw ReactorError(
                .badRequest,
                "pushFrame on '\(name)' was given \(width)x\(height), whose BGRA byte count "
                    + "does not fit in an Int — no buffer can be that large.",
                operation: "pushFrame")
        }

        let expected = byteCount.partialValue
        guard count >= expected else {
            // The FFI reads width * height * 4 bytes whatever it was handed, so
            // a short buffer is a read past the end rather than a smaller frame.
            throw ReactorError(
                .badRequest,
                "pushFrame on '\(name)' was given \(count) bytes for a "
                    + "\(width)x\(height) BGRA frame, which needs \(expected).",
                operation: "pushFrame")
        }
    }

    /// Hand checked BGRA pixels to the library. `checking` is how long the
    /// checks took, the part of the submit stage that is this SDK's.
    private func pushVideo(
        _ handle: OpaquePointer,
        track name: String,
        pixels: UnsafeRawBufferPointer,
        width: UInt32,
        height: UInt32,
        userData: UnsafeRawBufferPointer?,
        captureTimeUs: Int64?,
        checking: Duration
    ) {
        let started = ContinuousClock.now
        // The connection this frame belongs to; nothing between here and the
        // push can wait, so a reconnect has no time to land in between.
        let generation = ffi.pushBegin(handle)

        let base = pixels.bindMemory(to: UInt8.self).baseAddress
        let tag = userData.flatMap { $0.isEmpty ? nil : $0 }
        let tagBase = tag?.bindMemory(to: UInt8.self).baseAddress
        let tagLength = UInt32(tag?.count ?? 0)
        let elapsed = checking + (ContinuousClock.now - started)
        let bindingMs =
            Double(elapsed.components.seconds) * 1_000
            + Double(elapsed.components.attoseconds) / 1e15
        // A frame without a capture time reaches the library without one: 0
        // would be a real time, which a stepped session hands the model as the
        // frame's capture time.
        ffi.pushVideoFrame(
            handle, name, base, width, height, tagBase, tagLength, captureTimeUs, bindingMs,
            generation)
    }

    /// Push interleaved i16 PCM into a sendonly audio track.
    func push(
        track name: String,
        samples: [Int16],
        sampleRate: UInt32,
        channels: UInt32
    ) throws {
        let push = try preparePush(
            track: name, samples: samples, sampleRate: sampleRate, channels: channels)
        try withLiveHandle(track: name, method: "pushFrame", push)
    }

    /// Check interleaved i16 PCM for a sendonly audio track, and answer the
    /// push that sends it.
    func preparePush(
        track name: String,
        samples: [Int16],
        sampleRate: UInt32,
        channels: UInt32
    ) throws -> (OpaquePointer) -> Void {
        try requirePushable(track: name, kind: .audio, method: "pushFrame")

        guard [8000, 16000, 24000, 32000, 44100, 48000].contains(sampleRate),
            channels == 1 || channels == 2
        else {
            throw ReactorError(
                .badRequest,
                "audio requires 8000, 16000, 24000, 32000, 44100 or 48000 Hz "
                    + "and 1 or 2 channels; got \(sampleRate) Hz and \(channels) channels.",
                operation: "pushFrame")
        }

        guard channels > 0, samples.count % Int(channels) == 0 else {
            throw ReactorError(
                .badRequest,
                "pushFrame on '\(name)' was given \(samples.count) samples for "
                    + "\(channels) channel(s), which does not divide evenly.",
                operation: "pushFrame")
        }

        let perChannel = UInt32(samples.count / Int(channels))
        return { handle in
            samples.withUnsafeBufferPointer { buffer in
                self.ffi.pushAudioFrame(
                    handle, name, buffer.baseAddress, perChannel, sampleRate, channels)
            }
        }
    }

    /// Push one encoded video frame to a stepped session.
    func push(track name: String, encoded frame: EncodedFrame) throws {
        try withLiveHandle(
            track: name, method: "pushEncodedFrame", try preparePush(track: name, encoded: frame))
    }

    /// Check one encoded video frame for a stepped session, and answer the push
    /// that sends it.
    func preparePush(
        track name: String, encoded frame: EncodedFrame
    ) throws -> (OpaquePointer) -> Void {
        let method = "pushEncodedFrame"
        guard generation == .stepped else {
            throw ReactorError(
                .invalidState,
                "\(method) on '\(name)' needs a stepped session: create the client with "
                    + "generation: .stepped",
                operation: method)
        }
        // Said in its own words: the general kind check would point at the
        // audio push, which is not what someone holding H.264 is after.
        if let declaration = declaration(of: name), declaration.direction == .sendonly,
            declaration.kind != .video
        {
            throw ReactorError(
                .invalidState,
                "\(method) on '\(name)' goes nowhere: the session declares it "
                    + "\(declaration.kind.rawValue), and only a video track takes encoded frames.",
                operation: method)
        }
        try requirePushable(track: name, kind: .video, method: method)

        // Both dropped by the library with only a warning, so refused here.
        guard !frame.data.isEmpty else {
            throw ReactorError(
                .badRequest, "\(method) on '\(name)' was given an encoded frame with no data.",
                operation: method)
        }
        guard frame.width > 0, frame.height > 0 else {
            throw ReactorError(
                .badRequest,
                "\(method) on '\(name)' was given \(frame.width)x\(frame.height): width and "
                    + "height are the decoded frame's, and neither can be 0.",
                operation: method)
        }

        let tag = frame.userData.flatMap { $0.isEmpty ? nil : $0 } ?? Data()
        return { handle in
            frame.data.withUnsafeBytes { bytes in
                tag.withUnsafeBytes { tagBytes in
                    self.ffi.pushStepEncodedVideoFrame(
                        handle, name, frame.codec.encoding,
                        bytes.bindMemory(to: UInt8.self).baseAddress, bytes.count,
                        frame.width, frame.height,
                        tagBytes.isEmpty ? nil : tagBytes.bindMemory(to: UInt8.self).baseAddress,
                        UInt32(tagBytes.count), frame.captureTimeUs)
                }
            }
        }
    }

    /// Everything that has to be true before a push can reach the wire.
    ///
    /// Each of these is a case the FFI accepts and then does nothing about: it
    /// finds no sender, or the wrong kind of one, and returns. From the outside
    /// that is a loop pushing at 30fps into a model that receives nothing.
    private func requirePushable(
        track name: String,
        kind: TrackKind,
        method: String
    ) throws {
        guard state.withLock({ !$0.closed && $0.handle != nil }) else {
            throw ReactorError(
                .invalidState,
                "the client is closed, so \(method) on '\(name)' cannot run.",
                operation: method)
        }

        if let declaration = declaration(of: name) {
            guard declaration.direction == .sendonly else {
                throw ReactorError(
                    .invalidState,
                    "\(method) on '\(name)' goes nowhere: the session declares it "
                        + "\(declaration.direction.rawValue), so the model sends on it and this "
                        + "client receives. Use onFrame instead.",
                    operation: method)
            }
            guard declaration.kind == kind else {
                let expected =
                    declaration.kind == .video
                    ? "pushFrame(_:width:height:userData:captureTimeUs:)"
                    : "pushFrame(_:sampleRate:channels:)"
                throw ReactorError(
                    .invalidState,
                    "\(method) on '\(name)' goes nowhere: the session declares it "
                        + "\(declaration.kind.rawValue). Use \(expected) instead.",
                    operation: method)
            }
        }

        switch publishState(of: name) {
        case .published:
            return
        case .publishing:
            throw ReactorError(
                .invalidState,
                "'\(name)' is being published and has no sender behind it yet, so this frame "
                    + "would be dropped. Await publish() before pushing.",
                operation: method)
        case .unpublished:
            throw ReactorError(
                .invalidState,
                "'\(name)' is not published, so this frame would be dropped. Call publish() "
                    + "first — and again after any reconnect, which resumes recvonly tracks "
                    + "and nothing else.",
                operation: method)
        }
    }
}

extension Track {

    /// Whether this client has published this track's send slot.
    ///
    /// Kept by the binding, because the session records none of it: publishing is
    /// a request and unpublishing a notification, and neither leaves anything to
    /// query. It is forgotten whenever the status leaves `ready`.
    public var published: Bool {
        client?.publishState(of: name) == .published
    }

    /// Activate this track's send slot.
    ///
    /// Publishing is what puts a sender behind the slot; attaching media is
    /// separate, and a push before this completes is dropped by the library.
    ///
    /// **A publish does not survive the session leaving `ready`.** A reconnect
    /// resumes recvonly tracks and nothing else, so publish again after one.
    public func publish() async throws {
        guard let client else { return }
        try requireSendable(method: "publish")

        // Captured before the call and checked after it: everything below has to
        // be about the connection this publish was asked on.
        let generation = client.publishGeneration
        client.setPublishState(.publishing, for: name, ifGeneration: generation)
        do {
            _ = try await client.perform("publish_track") { handle, completion, userdata in
                self.name.withCString { namePointer in
                    client.ffi.publishTrack(handle, namePointer, completion, userdata)
                }
            }
        } catch {
            // Back to where it was: a failed publish that left the state at
            // `publishing` would refuse every later push with "await the
            // publish" for a publish that is never coming.
            client.setPublishState(.unpublished, for: name, ifGeneration: generation)
            throw error
        }

        guard client.setPublishState(.published, for: name, ifGeneration: generation) else {
            // The session left `ready` while this was in flight. The library
            // answered about a connection that is gone, and the one that came
            // back has no sender behind this slot — so reporting success here
            // would hand the caller a track that silently drops every push.
            throw ReactorError(
                .disconnected,
                "publish of '\(name)' was answered, but the session left ready before it "
                    + "completed, so the track is not published. Publish again — a reconnect "
                    + "resumes recvonly tracks and nothing else.",
                operation: "publish")
        }
    }

    /// Deactivate this track's send slot.
    ///
    /// Synchronous, because the library's own call is: a local status change plus
    /// a fire-and-forget notification, with no round trip to wait for.
    public func unpublish() throws {
        guard let client else { return }
        let handle = try client.requireOpenHandle(method: "unpublish", track: name)

        let failure = name.withCString { namePointer in
            String(
                takingOwnership: client.ffi.unpublishTrack(handle, namePointer),
                freeing: client.ffi.freeString)
        }

        if let failure {
            // Only a *successful* unpublish clears the state. Clearing it on a
            // failure makes the failure unretryable: the next unpublish would be
            // refused for a track this client still believes it published.
            throw ReactorError.decode(payload: failure)
        }
        client.setPublishState(.unpublished, for: name)
    }

    /// Pause this track's transceiver.
    ///
    /// Nothing is generated while paused, which from the outside looks like a
    /// frozen frame rather than an error.
    public func pause() async throws {
        guard let client else { return }
        _ = try await client.perform("pause_track") { handle, completion, userdata in
            self.name.withCString { namePointer in
                client.ffi.pauseTrack(handle, namePointer, completion, userdata)
            }
        }
    }

    /// Resume this track's transceiver.
    public func resume() async throws {
        guard let client else { return }
        _ = try await client.perform("resume_track") { handle, completion, userdata in
            self.name.withCString { namePointer in
                client.ffi.resumeTrack(handle, namePointer, completion, userdata)
            }
        }
    }

    // MARK: - Pushing media

    /// Push a BGRA frame into this track.
    ///
    /// - Parameters:
    ///   - pixels: `width * height * 4` bytes, blue-green-red-alpha.
    ///   - userData: bytes to tag the frame with. Their meaning is between the
    ///     caller and the model. A tag is dropped unless the far end declared
    ///     that it reads them, so tagging is safe whatever the far end supports.
    ///   - captureTimeUs: when this frame was captured, read from
    ///     ``Reactor/timeMicros()``. Pass the **same** value for every track of
    ///     one capture and the far end reads them as the one moment they are.
    ///     Without it the frame is stamped as it is pushed, so several tracks
    ///     capturing one moment arrive stamped microseconds apart.
    ///
    /// **Stepped sessions.** On a client created with `generation: .stepped`
    /// this sends no RTP: the frame, with its tag and capture time, goes to the
    /// runtime over the data channel as an `(height, width, 3)` `uint8` RGB
    /// frame — at once, ahead of any step after it, once the session is ready
    /// and the runtime takes pushed frames (one the channel cannot take is
    /// dropped and raised as an error event). A frame pushed before then, or to
    /// an older runtime, is buffered and sent with the next push or
    /// ``Reactor/step(state:commands:media:)`` — per track, in push order.
    /// Publish the track first, as for a streamed session.
    ///
    /// The buffer holds at most one data-channel message's worth of frame
    /// bytes, as a step can never send more: pushing faster than steps run
    /// drops the oldest frames, across tracks. Once the session's tracks are
    /// known, a push to a track the session does not take as input is dropped
    /// with a warning.
    public func pushFrame(
        _ pixels: Data,
        width: UInt32,
        height: UInt32,
        userData: Data? = nil,
        captureTimeUs: Int64? = nil
    ) throws {
        guard let client else { return }
        try pixels.withUnsafeBytes { pixelBytes in
            if let userData {
                try userData.withUnsafeBytes { tagBytes in
                    try client.push(
                        track: name, pixels: pixelBytes, width: width, height: height,
                        userData: tagBytes, captureTimeUs: captureTimeUs)
                }
            } else {
                try client.push(
                    track: name, pixels: pixelBytes, width: width, height: height,
                    userData: nil, captureTimeUs: captureTimeUs)
            }
        }
    }

    /// Push one frame laid out as `format`: ``PixelFormat/rgb`` is converted to
    /// BGRA, opaque, before the push, and must hold exactly `width * height * 3`
    /// bytes. Otherwise as ``pushFrame(_:width:height:userData:captureTimeUs:)``.
    public func pushFrame(
        _ pixels: Data,
        format: PixelFormat,
        width: UInt32,
        height: UInt32,
        userData: Data? = nil,
        captureTimeUs: Int64? = nil
    ) throws {
        try pushFrame(
            Reactor.bgra(pixels, format: format, width: width, height: height, track: name),
            width: width, height: height, userData: userData, captureTimeUs: captureTimeUs)
    }

    /// Push a BGRA frame the caller already holds as a buffer, copying nothing.
    public func pushFrame(
        _ pixels: UnsafeRawBufferPointer,
        width: UInt32,
        height: UInt32,
        userData: UnsafeRawBufferPointer? = nil,
        captureTimeUs: Int64? = nil
    ) throws {
        guard let client else { return }
        try client.push(
            track: name, pixels: pixels, width: width, height: height, userData: userData,
            captureTimeUs: captureTimeUs)
    }

    /// Push interleaved 16-bit PCM into this track.
    ///
    /// Capture rates: 8000, 16000, 24000, 32000, 44100 or 48000 Hz; mono or stereo.
    /// WebRTC resamples locally. Pace pushes at the capture rate. Partial 10 ms
    /// blocks are buffered and discarded on format change or disconnect.
    /// Local audio tracks still share the synthetic capture device.
    /// Unsupported rates or channel counts throw a `badRequest` error.
    ///
    /// **Stepped sessions.** On a client created with `generation: .stepped`
    /// each push goes as one planar `(channels, samples)` `int16` frame, sent or
    /// buffered for the next ``Reactor/step(state:commands:media:)`` as a video
    /// frame is. A step frame carries no sample rate, so push at the rate the
    /// model's track declares. The buffer is the one video frames share, with
    /// the same limit.
    public func pushFrame(
        _ samples: [Int16],
        sampleRate: UInt32 = 48000,
        channels: UInt32 = 1
    ) throws {
        guard let client else { return }
        try client.push(
            track: name, samples: samples, sampleRate: sampleRate, channels: channels)
    }

    /// Push one encoded video frame, its bytes as they are, to the runtime.
    ///
    /// Stepped sessions only: like ``pushFrame(_:width:height:userData:captureTimeUs:)``
    /// there, this sends the frame to the runtime at once, or buffers it for the
    /// next ``Reactor/step(state:commands:media:)``. `frame.data`
    /// is one H.264 access unit, and `frame.width` and `frame.height` the frame
    /// it decodes to:
    ///
    /// ```swift
    /// for unit in window {   // keyframe first
    ///     try camera.pushEncodedFrame(EncodedFrame(unit, width: 1280, height: 720))
    /// }
    /// let result = try await reactor.step()
    /// ```
    ///
    /// The runtime decodes a track's encoded frames as one stream, as they
    /// arrive, and the model reads RGB frames as if they had been pushed raw. So
    /// push them in decode order, starting at a keyframe. A pushed frame that
    /// does not decode raises an `input_decode_failed` error event naming the
    /// track, whose next frame must then be a keyframe; a step whose buffered
    /// frames do not decode is refused with
    /// ``ReactorError/Code/stepRefused``. Encoded and raw pushes to one track
    /// keep their push order, and share the raw pushes' buffer and its limit.
    ///
    /// - Throws: ``ReactorError``:
    ///   - ``ReactorError/Code/invalidState`` — not a stepped client, a closed
    ///     one, a track that is recvonly or audio, or one not published.
    ///   - ``ReactorError/Code/badRequest`` — a frame with no data, or a width
    ///     or height of 0.
    public func pushEncodedFrame(_ frame: EncodedFrame) throws {
        guard let client else { return }
        try client.push(track: name, encoded: frame)
    }

    /// Push one encoded video frame to the runtime, from its parts.
    ///
    /// The same as ``pushEncodedFrame(_:)`` with an ``EncodedFrame`` made of
    /// these arguments.
    public func pushEncodedFrame(
        _ data: Data,
        width: UInt32,
        height: UInt32,
        codec: EncodedFrame.Codec = .h264,
        userData: Data? = nil,
        captureTimeUs: Int64? = nil
    ) throws {
        try pushEncodedFrame(
            EncodedFrame(
                data, width: width, height: height, codec: codec, userData: userData,
                captureTimeUs: captureTimeUs))
    }

    /// Check one of a step's ``StepMediaFrame``s as its own push would, and
    /// answer the push that sends it. Nothing reaches the library until the
    /// answer is called.
    func preparePush(_ frame: StepMediaFrame) throws -> (OpaquePointer) -> Void {
        guard let client else { return { _ in } }
        switch frame {
        case .video(let pixels, let width, let height, let userData, let captureTimeUs, let format):
            return try client.preparePush(
                track: name,
                pixels: Reactor.bgra(
                    pixels, format: format, width: width, height: height, track: name),
                width: width, height: height, userData: userData, captureTimeUs: captureTimeUs)
        case .audio(let samples, let sampleRate, let channels):
            return try client.preparePush(
                track: name, samples: samples, sampleRate: sampleRate, channels: channels)
        case .encoded(let encoded):
            return try client.preparePush(track: name, encoded: encoded)
        }
    }

    /// Refuse an operation that needs a track this client can send on.
    private func requireSendable(method: String) throws {
        guard let declaration = client?.declaration(of: name) else { return }
        guard declaration.direction == .sendonly else {
            throw ReactorError(
                .invalidState,
                "\(method) on '\(name)' is not something this client can do: the session "
                    + "declares it \(declaration.direction.rawValue), so the model sends on it.",
                operation: method)
        }
    }
}

extension EncodedFrame.Codec {

    /// The wire's `FrameEncoding`, as `reactor_push_step_encoded_video_frame`
    /// takes it.
    var encoding: Int32 {
        switch self {
        case .h264: Int32(REACTOR_FRAME_ENCODING_H264)
        }
    }
}
