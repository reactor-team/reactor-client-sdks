import Foundation

extension Reactor {

    /// A stream on one input track: a run of frames with a start and an end,
    /// sent on the data channel as fast as the caller has them — one reply of
    /// speech, say, which a talking-avatar model renders as it arrives. Open one
    /// with ``Track/openStream()``.
    ///
    /// Experimental: may change in a minor release.
    ///
    /// ```swift
    /// let reply = try reactor.track("agent_audio").openStream()
    /// for chunk in speech {               // int16 PCM, as it is generated
    ///     try reply.write(chunk, sampleRate: 24000)
    /// }
    /// try reply.end()
    /// ```
    ///
    /// The model reads every frame tagged with the stream's ``id``, then an end
    /// frame. The first write starts the stream, and an audio stream's sample
    /// rate and channel count hold for every later write. ``end()`` ends it; so
    /// does its connection closing, after which every write throws
    /// ``ReactorError/Code/invalidState`` — after a reconnect, open a new one. A
    /// write that throws sends nothing.
    ///
    /// When the runtime refuses the stream (a fifth stream open on the track, or
    /// a track another client holds), ``Reactor/onError(_:)`` reports
    /// ``ReactorError/Code/streamRefused`` naming the stream's id, and every
    /// later write and ``end()`` throws it.
    ///
    /// ``close()`` releases the stream, ending it first, best effort, when it
    /// sent frames and has not ended; releasing the last reference closes it the
    /// same way. Calls from several threads are taken one at a time.
    ///
    /// Nested in ``Reactor`` because Foundation declares an `InputStream` too:
    /// `Reactor.InputStream` names this one wherever both are imported.
    public final class InputStream: Sendable {

        /// The stream's id, as the model reads it in each frame's metadata and
        /// as a ``ReactorError/Code/streamRefused`` error names it.
        public let id: String

        /// The input track the stream feeds.
        public let trackName: String

        /// `nil` when the track's declaration could not be read at open; the
        /// library then makes the kind check itself.
        private let kind: TrackKind?

        private let ffi: FFI

        // The native stream, `nil` once closed. Held for the whole of every call
        // into the library: the stream must not be freed while a write is using
        // it.
        private let stream: Locked<OpaquePointer?>

        init(stream: OpaquePointer, trackName: String, kind: TrackKind?, ffi: FFI) {
            self.ffi = ffi
            self.trackName = trackName
            self.kind = kind
            // Borrowed from the stream; copied before anything can free it.
            self.id = String(borrowing: ffi.inputStreamID(stream)) ?? ""
            self.stream = Locked(stream)
        }

        deinit {
            close()
        }

        /// Whether ``close()`` has run.
        public var isClosed: Bool {
            stream.withLock { $0 == nil }
        }

        // MARK: - Writing

        /// Send interleaved 16-bit PCM, at once.
        ///
        /// From 8000 to 192000 Hz with 1 to 8 channels. The runtime mixes it to
        /// mono and resamples it to the track's rate. The first write fixes the
        /// stream's rate and channels, and every later write must match. Audio
        /// larger than one data-channel message is sent as several. Nothing
        /// paces a stream: write as fast as the audio is produced.
        ///
        /// - Throws: ``ReactorError``:
        ///   - ``ReactorError/Code/invalidState`` — a stream on a video track, a
        ///     closed or ended stream, one whose connection closed, no samples,
        ///     or a format out of range or different from the first write's.
        ///   - ``ReactorError/Code/badRequest`` — a sample count that does not
        ///     divide by `channels`.
        ///   - ``ReactorError/Code/streamRefused`` — a stream the runtime refused.
        ///   - ``ReactorError/Code/disconnected`` — the session is not ready.
        public func write(
            _ samples: [Int16], sampleRate: UInt32 = 48000, channels: UInt32 = 1
        ) throws {
            let method = "write"
            try requireKind(.audio, method: method)

            guard channels > 0, samples.count % Int(channels) == 0,
                let perChannel = UInt32(exactly: samples.count / Int(channels))
            else {
                throw ReactorError(
                    .badRequest,
                    "\(method) on stream '\(id)' was given \(samples.count) samples for "
                        + "\(channels) channel(s), which does not divide evenly.",
                    operation: method)
            }

            try call(method) { stream in
                samples.withUnsafeBufferPointer { buffer in
                    ffi.inputStreamWriteAudio(
                        stream, buffer.baseAddress, perChannel, sampleRate, channels)
                }
            }
        }

        /// Send one BGRA picture, at once.
        ///
        /// - Parameters:
        ///   - pixels: exactly `width * height * 4` bytes, blue-green-red-alpha.
        ///   - captureTimeUs: when the picture was captured, read from
        ///     ``Reactor/timeMicros()``. Without it the picture carries no
        ///     capture time.
        ///
        /// The model reads it as RGB, with the stream's metadata: a stream's
        /// frames carry no tag of their own. A picture is sent in one
        /// data-channel message and cannot be split.
        ///
        /// - Throws: ``ReactorError``:
        ///   - ``ReactorError/Code/invalidState`` — a stream on an audio track, a
        ///     closed or ended stream, or one whose connection closed.
        ///   - ``ReactorError/Code/badRequest`` — a byte count that is not
        ///     `width * height * 4`.
        ///   - ``ReactorError/Code/messageTooLarge`` — a picture larger than one
        ///     data-channel message.
        ///   - ``ReactorError/Code/streamRefused`` — a stream the runtime refused.
        ///   - ``ReactorError/Code/disconnected`` — the session is not ready.
        public func write(
            _ pixels: Data, width: UInt32, height: UInt32, captureTimeUs: Int64? = nil
        ) throws {
            try pixels.withUnsafeBytes { (bytes: UnsafeRawBufferPointer) in
                try write(bytes, width: width, height: height, captureTimeUs: captureTimeUs)
            }
        }

        /// Send one picture laid out as `format`: ``PixelFormat/rgb`` is
        /// converted to BGRA, opaque, before the write, and must hold exactly
        /// `width * height * 3` bytes. Otherwise as
        /// ``write(_:width:height:captureTimeUs:)``.
        public func write(
            _ pixels: Data, format: PixelFormat, width: UInt32, height: UInt32,
            captureTimeUs: Int64? = nil
        ) throws {
            try requireKind(.video, method: "write")
            try write(
                Reactor.bgra(
                    pixels, format: format, width: width, height: height, track: trackName,
                    method: "write"),
                width: width, height: height, captureTimeUs: captureTimeUs)
        }

        /// Send one BGRA picture the caller already holds as a buffer, copying
        /// nothing. Otherwise as
        /// ``write(_:width:height:captureTimeUs:)``.
        public func write(
            _ pixels: UnsafeRawBufferPointer, width: UInt32, height: UInt32,
            captureTimeUs: Int64? = nil
        ) throws {
            let method = "write"
            try requireKind(.video, method: method)

            // Checked rather than `Int(width) * Int(height) * 4`, which traps on
            // dimensions near UInt32.max instead of refusing them.
            let pixelCount = Int(width).multipliedReportingOverflow(by: Int(height))
            let byteCount =
                pixelCount.overflow
                ? (partialValue: 0, overflow: true)
                : pixelCount.partialValue.multipliedReportingOverflow(by: 4)
            guard !byteCount.overflow, pixels.count == byteCount.partialValue else {
                let needed =
                    byteCount.overflow
                    ? "more than an Int can count"
                    : String(byteCount.partialValue)
                throw ReactorError(
                    .badRequest,
                    "\(method) on stream '\(id)' was given \(pixels.count) bytes for a "
                        + "\(width)x\(height) BGRA picture, which needs exactly \(needed).",
                    operation: method)
            }

            try call(method) { stream in
                ffi.inputStreamWriteVideo(
                    stream, pixels.bindMemory(to: UInt8.self).baseAddress, pixels.count, width,
                    height, captureTimeUs)
            }
        }

        // MARK: - Ending and releasing

        /// End the stream: the model reads its end frame after its last one.
        ///
        /// A stream that sent nothing, or has ended, returns and sends nothing.
        ///
        /// - Throws: ``ReactorError``, and the stream stays open:
        ///   - ``ReactorError/Code/invalidState`` — a closed stream.
        ///   - ``ReactorError/Code/streamRefused`` — a stream the runtime refused.
        ///   - ``ReactorError/Code/disconnected`` — the session is not ready.
        public func end() throws {
            try call("end") { stream in ffi.inputStreamEnd(stream) }
        }

        /// Release the stream, ending it first, best effort, when it sent frames
        /// and has not ended.
        ///
        /// Idempotent. Called for you when the last reference goes away. Every
        /// later write and ``end()`` throws ``ReactorError/Code/invalidState``.
        public func close() {
            stream.withLock { pointer -> Void in
                guard let live = pointer else { return }
                pointer = nil
                ffi.inputStreamFree(live)
            }
        }

        // MARK: - Internals

        /// Refuse a write of the other kind, naming the one the track takes. A
        /// write the library would refuse anyway, refused here with the fix in it.
        private func requireKind(_ wanted: TrackKind, method: String) throws {
            guard let kind, kind != wanted else { return }
            let expected =
                kind == .video
                ? "write(_:width:height:captureTimeUs:)"
                : "write(_:sampleRate:channels:)"
            throw ReactorError(
                .invalidState,
                "\(method) on stream '\(id)' goes nowhere: it feeds \(kind.rawValue) track "
                    + "'\(trackName)'. Use \(expected) instead.",
                operation: method)
        }

        /// Run `body` with the live stream, under the lock ``close()`` takes, and
        /// throw the error object it returns.
        private func call(
            _ method: String, _ body: (OpaquePointer) -> UnsafeMutablePointer<CChar>?
        ) throws {
            let failure = try stream.withLock { pointer -> String? in
                guard let live = pointer else {
                    throw ReactorError(
                        .invalidState,
                        "\(method) on stream '\(id)' cannot run: the stream is closed. Open a "
                            + "new one with openStream().",
                        operation: method)
                }
                // Heap-allocated for this caller, and only on a failure.
                return String(takingOwnership: body(live), freeing: ffi.freeString)
            }
            if let failure {
                throw ReactorError.decode(payload: failure)
            }
        }
    }

    /// Open a stream on the input track `name`; see ``Track/openStream()``.
    func openStream(track name: String) throws -> InputStream {
        let method = "openStream"
        let declared = self.declaration(of: name)
        if let declared, declared.direction != .sendonly {
            throw ReactorError(
                .invalidState,
                "\(method) on '\(name)' goes nowhere: the session declares it "
                    + "\(declared.direction.rawValue), so the model sends on it and this "
                    + "client receives. Use onFrame instead.",
                operation: method)
        }

        typealias Opened = (stream: OpaquePointer?, failure: String?)
        let opened: Opened? = withHandle(else: nil) { handle in
            var errorOut: UnsafeMutablePointer<CChar>?
            let stream = name.withCString { namePointer in
                ffi.openStream(handle, namePointer, &errorOut)
            }
            // Heap-allocated for this caller, and only on a refusal.
            return (
                stream: stream,
                failure: String(takingOwnership: errorOut, freeing: ffi.freeString)
            )
        }
        guard let opened else {
            throw ReactorError(
                .invalidState, "the client is closed, so \(method) on '\(name)' cannot run.",
                operation: method)
        }
        guard let stream = opened.stream else {
            throw ReactorError.decode(payload: opened.failure)
        }
        return InputStream(
            stream: stream, trackName: name,
            kind: declared?.kind ?? self.declaration(of: name)?.kind, ffi: ffi)
    }
}

extension Reactor.InputStream: CustomStringConvertible {

    /// The id, the track, and whether the stream is still open.
    public var description: String {
        "InputStream(\(id), \(trackName), \(isClosed ? "closed" : "open"))"
    }
}

extension Track {

    /// Open a stream on this input track: a run of frames with a start and an
    /// end, sent on the data channel as fast as the caller has them. Sends
    /// nothing until the first write.
    ///
    /// Experimental: may change in a minor release.
    ///
    /// ```swift
    /// let reply = try reactor.track("agent_audio").openStream()
    /// for chunk in speech {
    ///     try reply.write(chunk, sampleRate: 24000)
    /// }
    /// try reply.end()
    /// ```
    ///
    /// The model reads each frame tagged with the stream's id, then an end
    /// frame, and up to four streams can be open on a track at once. A stream
    /// needs no ``publish()``: its first frames give the track to this client.
    /// It works in streamed and stepped sessions, and in a stepped session its
    /// frames keep their place among the steps sent around them. It needs
    /// reactor-runtime 3.13.0 or later.
    ///
    /// The stream holds no reference to the client: it outlives a closed or
    /// released ``Reactor``, and its writes then throw.
    ///
    /// - Throws: ``ReactorError`` with ``ReactorError/Code/invalidState`` for a
    ///   recvonly track, a closed or released client, a session that is not
    ///   ready, a track that is not one of its input tracks, or a runtime that
    ///   takes no streams on it.
    public func openStream() throws -> Reactor.InputStream {
        guard let client else {
            throw ReactorError(
                .invalidState,
                "openStream on '\(name)' cannot run: the Reactor that owns this track has been "
                    + "released.",
                operation: "openStream")
        }
        return try client.openStream(track: name)
    }
}
