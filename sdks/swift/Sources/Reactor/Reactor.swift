import CReactorFFI
import Foundation

/// A Reactor client.
///
/// ```swift
/// let reactor = try Reactor(model: "reactor/helios", jwt: token)
/// let statusSubscription = reactor.onStatus { print("status:", $0) }
/// try await reactor.connect()
/// ```
///
/// The object model matches the other Reactor SDKs: the client owns the
/// connection, and media lives on ``Track`` rather than here.
///
/// ## Threading
///
/// Control-event handlers run on a serial queue the SDK owns — never on the
/// thread the library called on — so a handler can touch its own state without a
/// lock. Pass `eventQueue: .main` to have them run on the main queue instead.
///
/// `async` calls resume on the library's own completion thread, deliberately not
/// through that queue: `await reactor.connect()` from the main actor would
/// otherwise be waiting for a queue that is waiting for it.
public final class Reactor: @unchecked Sendable {

    /// The coordinator this SDK talks to unless told otherwise.
    public static let defaultAPIURL = "https://api.reactor.inc"

    /// Where a coordinator run locally listens.
    public static let localAPIURL = "http://localhost:8080"

    /// The coordinator a call should actually reach.
    ///
    /// Mirrors the Python SDK: asking for local dev without naming a URL means
    /// the local coordinator, not the production one over plaintext.
    ///
    /// Written once and used by everything that talks to a coordinator, because
    /// two copies drifted the moment there were two. With only the client
    /// initialiser resolving it, `Reactor(model:apiKey:local: true)` exchanged
    /// its key at `https://api.reactor.inc` and then pointed the client it
    /// created at `http://localhost:8080` — local development either failed to
    /// authenticate or ran on a token minted by the wrong coordinator.
    static func resolveAPIURL(_ apiURL: String, local: Bool) -> String {
        (local && apiURL == Reactor.defaultAPIURL) ? Reactor.localAPIURL : apiURL
    }

    /// Reported to the coordinator as `client_info.sdk_type`.
    ///
    /// Every binding reaches the platform through the same FFI entry point,
    /// which would otherwise report `ffi` for all of them — this is what lets
    /// the coordinator tell Swift traffic from Python's and C++'s.
    static let sdkType = "swift"

    let ffi: FFI
    private let dispatcher: EventDispatcher
    let state = Locked(State())

    /// Held for the duration of every synchronous call into the library, and by
    /// ``close()`` around `reactor_destroy`.
    ///
    /// Reading the handle under `state`'s lock and calling with it afterwards is
    /// not enough: the ABI requires a live handle *at call time*, so a `close()`
    /// landing between the read and the call is a use-after-free rather than a
    /// stale value. This is the barrier that closes that window.
    ///
    /// It is deliberately a second lock rather than `state`'s. `reactor_destroy`
    /// blocks until every callback in flight has returned and those callbacks
    /// take `state`'s lock — holding that one across destroy would deadlock with
    /// the library's own thread. They never take this one, which is what makes
    /// it safe to hold here.
    ///
    /// Lock order is always this one first, then `state`. Nothing acquires them
    /// the other way round.
    private let abiBarrier = NSLock()

    /// The token this client authenticates with, which a clip download needs
    /// too: the coordinator-hosted playlist is fetched with it.
    let jwt: String?

    /// Whether this client was created for a local coordinator, whose
    /// certificate a download has to accept as well.
    let isLocal: Bool

    /// How this client's sessions generate: ``Generation/streamed`` or
    /// ``Generation/stepped``. Fixed at creation.
    public let generation: Generation

    /// Everything mutable, in one place, behind one lock.
    struct State {
        var handle: OpaquePointer?
        var context: CallbackContext?
        var closed = false
        var statusHandlers: [UUID: @Sendable (ReactorStatus) -> Void] = [:]
        var errorHandlers: [UUID: @Sendable (ReactorError) -> Void] = [:]
        var pending: [ObjectIdentifier: any PendingOperation] = [:]

        /// One `Track` per name, so handlers registered on it stay registered —
        /// including across a reconnect, which renegotiates everything else.
        var tracks: [String: Track] = [:]

        /// SDP media ids, as `on_track` reports them.
        var mids: [String: String] = [:]

        /// Frame handlers, per declared track name. Called inline on the
        /// library's delivery thread.
        var videoHandlers: [String: [UUID: VideoSink]] = [:]
        var audioHandlers: [String: [UUID: @Sendable (AudioFrame) -> Void]] = [:]

        /// Which send slots this client believes it has published. The session
        /// records none of this — see PublishState.
        var publishStates: [String: PublishState] = [:]

        var messageHandlers: [UUID: @Sendable (JSONValue) -> Void] = [:]
        var runtimeMessageHandlers: [UUID: @Sendable (JSONValue) -> Void] = [:]
        /// Bumped every time the publish states are dropped wholesale, so a
        /// publish that was in flight across the drop can tell that its answer
        /// is about a connection that no longer exists. See
        /// `Reactor+Sending.swift`.
        var publishGeneration: UInt64 = 0

        /// Clip downloads in flight. Unlike `pending`, these are **not** bounded
        /// by reactor_destroy — see DownloadOperation.
        var downloads: [ObjectIdentifier: DownloadOperation] = [:]
    }

    // MARK: - Lifecycle

    /// Create a client for `model`, named `owner/name`.
    ///
    /// A bare name resolves under `reactor/`, so it works by luck of ownership
    /// and answers 403 for anyone else's model. Write the owner.
    ///
    /// Nothing connects here: the handle exists, and ``connect(sessionID:connectionID:)``
    /// is what creates or adopts a session.
    ///
    /// - Parameters:
    ///   - generation: how the session generates. ``Generation/streamed``, the
    ///     default, generates continuously over the model's media tracks;
    ///     ``Generation/stepped`` generates one
    ///     ``step(state:commands:media:)`` at a time, and ``connect(sessionID:connectionID:)`` then fails with
    ///     ``ReactorError/Code/generationModeMismatch`` when the runtime does not
    ///     start the session that way — as one without stepped generation will
    ///     not.
    ///   - stepTimeout: how long a step may take, generation included, before it
    ///     fails with ``ReactorError/Code/requestTimeout``. Stepped sessions
    ///     only; `nil` keeps the library's default of 300 seconds.
    ///   - maxMessageSize: the largest data-channel message, in bytes, the
    ///     client declares and accepts, from 256 KiB to 1 GiB; `nil` keeps the
    ///     library's default of 256 MiB. A connection carries the smaller of
    ///     this and the runtime's own limit, which is 64 MiB unless the model
    ///     raises it, so a step whose result is larger than either fails with
    ///     ``ReactorError/Code/stepResultTooLarge``.
    ///
    /// - Throws: ``ReactorError`` with ``ReactorError/Code/versionMismatch`` when
    ///   the loaded `libreactor_ffi` speaks a different ABI than this SDK was
    ///   built against — the one failure that has to be caught before any call,
    ///   because past it the stack is corrupted rather than an error reported.
    ///   ``ReactorError/Code/badRequest`` for a `stepTimeout` that is not
    ///   positive, or that was given to a streamed client, and for a
    ///   `maxMessageSize` outside 256 KiB to 1 GiB.
    ///
    /// `extraHeaders` are sent on every coordinator and signaling request this
    /// client makes. Reserved names are rejected by ``connect(sessionID:connectionID:)``.
    public convenience init(
        model: String,
        jwt: String? = nil,
        apiURL: String = Reactor.defaultAPIURL,
        local: Bool = false,
        autoResumeTracks: Bool = true,
        generation: Generation = .streamed,
        stepTimeout: Duration? = nil,
        maxMessageSize: UInt64? = nil,
        extraHeaders: [String: String] = [:],
        eventQueue: DispatchQueue? = nil
    ) throws {
        try self.init(
            model: model,
            jwt: jwt,
            apiURL: apiURL,
            local: local,
            autoResumeTracks: autoResumeTracks,
            generation: generation,
            stepTimeout: stepTimeout,
            maxMessageSize: maxMessageSize,
            extraHeaders: extraHeaders,
            eventQueue: eventQueue,
            ffi: .system
        )
    }

    private static func encodeHeaders(_ headers: [String: String]) throws -> Data {
        let encoder = JSONEncoder()
        encoder.outputFormatting = [.sortedKeys]
        return try encoder.encode(headers)
    }

    /// The initialiser the tests use, with the library injected.
    init(
        model: String,
        jwt: String?,
        apiURL: String,
        local: Bool,
        autoResumeTracks: Bool = true,
        generation: Generation = .streamed,
        stepTimeout: Duration? = nil,
        maxMessageSize: UInt64? = nil,
        extraHeaders: [String: String] = [:],
        eventQueue: DispatchQueue?,
        ffi: FFI
    ) throws {
        try ABI.check(ffi)
        let stepTimeoutSeconds = try Reactor.validateStepTimeout(stepTimeout, for: generation)
        try Reactor.validateMaxMessageSize(maxMessageSize)

        self.ffi = ffi
        self.dispatcher = eventQueue.map(EventDispatcher.init(queue:)) ?? EventDispatcher()
        self.jwt = jwt
        self.isLocal = local
        self.generation = generation

        let resolvedURL = Reactor.resolveAPIURL(apiURL, local: local)

        // A JSON object, or nil when there is nothing to send.
        let extraHeadersJSON: String? =
            extraHeaders.isEmpty
            ? nil
            : String(
                decoding: try Self.encodeHeaders(extraHeaders),
                as: UTF8.self)

        let context = CallbackContext(client: self)
        // Retained by hand, and released only once reactor_destroy answers 0.
        // Until then the library may still be holding this pointer.
        let userdata = Unmanaged.passRetained(context).toOpaque()

        var callbacks = ReactorCallbacks()
        callbacks.on_status = statusTrampoline
        callbacks.on_error = errorTrampoline
        callbacks.on_track = trackTrampoline
        callbacks.on_message = messageTrampoline
        callbacks.on_runtime_message = runtimeMessageTrampoline
        // Media, unlike everything above, is delivered inline on the library's
        // own thread and never through the dispatcher. See Track.onFrame.
        callbacks.on_frame = frameTrampoline
        callbacks.on_audio = audioTrampoline
        callbacks.userdata = userdata

        // The FFI copies the struct's contents at create time (see create_impl in
        // crates/reactor-ffi/src/lib.rs), so it does not have to outlive this call.
        let created: Result<OpaquePointer?, ReactorError> = withUnsafePointer(to: &callbacks) {
            callbacksPointer in
            if generation == .streamed && maxMessageSize == nil {
                // Mode 0 is synthetic, always. Nothing here reaches reactor_create,
                // which would take the audio device mode from an environment
                // variable — and a library whose audience is apps and scripts must
                // never let an env var put a live microphone on the wire because a
                // model happened to declare a sendonly audio track.
                return .success(
                    ffi.createWithADM(
                        resolvedURL, model, jwt, local ? 1 : 0, autoResumeTracks ? 1 : 0,
                        callbacksPointer, 0, ReactorSDK.version, Reactor.sdkType,
                        extraHeadersJSON))
            }
            // The generation mode and the message limit are creation options, and
            // only the options-taking entry takes them.
            return Reactor.createWithOptions(
                ffi: ffi, apiURL: resolvedURL, model: model, jwt: jwt,
                callbacks: callbacksPointer,
                options: CreateOptions(
                    local: local, autoResumeTracks: autoResumeTracks,
                    generation: generation.rawValue,
                    stepTimeoutSeconds: stepTimeoutSeconds, maxMessageSize: maxMessageSize,
                    extraHeaders: extraHeaders.isEmpty ? nil : extraHeaders))
        }

        let handle: OpaquePointer?
        switch created {
        case .success(let value):
            handle = value
        case .failure(let error):
            // Refused with a reason: nothing was created, so nothing holds the
            // context either.
            Unmanaged<CallbackContext>.fromOpaque(userdata).release()
            throw error
        }

        guard let handle else {
            // Documented as allocation failure only, so there is nothing to
            // retry and nothing the caller did wrong.
            Unmanaged<CallbackContext>.fromOpaque(userdata).release()
            throw ReactorError(
                .internalError, "libreactor_ffi could not create a client", operation: "create")
        }

        state.withLock {
            $0.handle = handle
            $0.context = context
        }
    }

    deinit {
        close()
    }

    /// Call into the library with a handle it still owns, or answer `fallback`.
    ///
    /// Every synchronous entry into the ABI goes through here, which is what
    /// makes the handle valid for the whole of `body` rather than only at the
    /// moment it was read. See ``abiBarrier``.
    ///
    /// Not `private`, because the operations live in `Reactor+*.swift` and every
    /// one of them needs this: an entry into the ABI that does not go through
    /// here is one `close()` can still overtake.
    func withHandle<Result>(
        else fallback: Result,
        _ body: (OpaquePointer) -> Result
    ) -> Result {
        abiBarrier.lock()
        defer { abiBarrier.unlock() }
        let handle = state.withLock { $0.closed ? nil : $0.handle }
        guard let handle else { return fallback }
        return body(handle)
    }

    /// Destroy the client and release the native handle.
    ///
    /// Idempotent. Called for you when the last reference goes away; call it
    /// yourself when you want the session's resources released at a known point.
    ///
    /// This does **not** end the session server-side — ``disconnect()`` does. A
    /// creator that goes away without disconnecting orphans the session, and the
    /// next run cannot start until it clears.
    public func close() {
        // The handle comes out from under the lock, and destroy is called
        // without it. reactor_destroy blocks until every callback in flight has
        // returned, and those callbacks take this same lock — holding it across
        // the call would be a deadlock with the library's own thread.
        let (handle, context, pending) = state.withLock {
            state -> (OpaquePointer?, CallbackContext?, [any PendingOperation]) in
            guard !state.closed else { return (nil, nil, []) }
            state.closed = true
            let handle = state.handle
            let context = state.context
            let pending = Array(state.pending.values)
            state.handle = nil
            state.context = nil
            state.pending = [:]
            state.statusHandlers = [:]
            state.errorHandlers = [:]
            state.videoHandlers = [:]
            state.audioHandlers = [:]
            state.mids = [:]
            state.publishStates = [:]
            state.messageHandlers = [:]
            state.runtimeMessageHandlers = [:]
            state.publishGeneration &+= 1
            return (handle, context, pending)
        }

        guard let handle else { return }

        // Downloads first, and separately: reactor_destroy bounds the calls
        // above, but a download was told to outlive this handle. Its caller has
        // to be settled by us or by nobody.
        abandonDownloads()

        // Settle first, destroy second. An operation the library will now never
        // answer leaves its caller awaiting for the life of the process, and a
        // caller told "aborted" can at least decide what to do.
        for operation in pending {
            operation.abandon(
                ReactorError(
                    .aborted,
                    "the client was closed before \(operation.operation) completed",
                    operation: operation.operation))
        }

        // `closed` is already set, so nothing new can enter the ABI. Taking the
        // barrier waits for whatever was already inside — a status read holding
        // this handle, or an operation that has not yet reached its FFI entry —
        // because destroy requires the handle to be live at call time and so do
        // they.
        abiBarrier.lock()
        let quiesced = ffi.destroy(handle)
        abiBarrier.unlock()

        if quiesced == 0 {
            // No callback is running and none will start: releasing is safe.
            if let context {
                Unmanaged.passUnretained(context).release()
            }
            // And the same for every operation still outstanding. Their
            // `passRetained` userdata is balanced by the completion trampoline,
            // which destroy has just promised will never run for them — so
            // without this each one leaks itself, its continuation, and whatever
            // that continuation retains.
            for operation in pending where operation.claimRetainedReference() {
                operation.releaseRetainedReference()
            }
        } else {
            // A callback is still executing and could not be waited for. The
            // pointers must stay alive; leaking them is correct and freeing them
            // is a use-after-free.
            if let context {
                OrphanedCallbacks.keep(context)
            }
        }
    }

    // MARK: - Connection

    /// Create a session, or adopt one by id, and establish the transport.
    ///
    /// - Parameters:
    ///   - sessionID: an existing session to adopt. `nil` creates a new one.
    ///   - connectionID: a connection id a backend already registered for this
    ///     session. `nil` registers a new one, which is what almost every caller
    ///     wants.
    ///
    /// - Throws: on a stepped client, ``ReactorError/Code/generationModeMismatch``
    ///   when the runtime does not report starting the session stepped — a
    ///   runtime without stepped generation ignores the request, and this client
    ///   would otherwise wait on steps from a streaming session — and
    ///   ``ReactorError/Code/dataChannelChunkingRequired`` when this library or
    ///   the runtime did not negotiate data-channel chunking, which a step needs.
    public func connect(sessionID: String? = nil, connectionID: UInt32? = nil) async throws {
        _ = try await perform("connect") { handle, completion, userdata in
            withOptionalCString(sessionID) { sessionPointer in
                if let connectionID {
                    withUnsafePointer(to: connectionID) { connectionPointer in
                        self.ffi.connect(
                            handle, sessionPointer, connectionPointer, completion, userdata)
                    }
                } else {
                    self.ffi.connect(handle, sessionPointer, nil, completion, userdata)
                }
            }
        }
    }

    /// End the session server-side.
    ///
    /// Not recoverable: to keep the session across a transient failure, or to
    /// cycle a live connection deliberately, use ``reconnect()`` instead.
    public func disconnect() async throws {
        _ = try await perform("disconnect") { handle, completion, userdata in
            self.ffi.disconnect(handle, completion, userdata)
        }
    }

    /// Reconnect using the existing session.
    ///
    /// Tears down the live connection first if there is one, without ending the
    /// session server-side. Fails when there is no session to reconnect to.
    ///
    /// Note that a reconnect resumes recvonly tracks — unless ``init(model:jwt:apiURL:local:autoResumeTracks:generation:stepTimeout:maxMessageSize:extraHeaders:eventQueue:)``
    /// was given `autoResumeTracks: false` at creation, which this client keeps
    /// for its whole lifetime — and nothing else: anything this client published
    /// before it is not published after it.
    public func reconnect() async throws {
        _ = try await perform("reconnect") { handle, completion, userdata in
            self.ffi.reconnect(handle, completion, userdata)
        }
    }

    // MARK: - Reading the session

    /// Where the client is in its connection lifecycle.
    ///
    /// Read from the library each time rather than cached from the last event: a
    /// cached answer goes on claiming `ready` after a transport drop that no
    /// handler was registered for.
    public var status: ReactorStatus {
        withHandle(else: .disconnected) { handle in
            // A static string. Copied, never freed.
            guard let text = String(borrowing: ffi.status(handle)) else { return .disconnected }
            return ReactorStatus(ffiValue: text)
        }
    }

    /// The current session's id, or `nil` when there is no session.
    public var sessionID: String? {
        withHandle(else: nil) { handle in
            // Heap-allocated by the library and owned by this caller.
            String(takingOwnership: ffi.sessionID(handle), freeing: ffi.freeString)
        }
    }

    /// Whether ``close()`` has run.
    public var isClosed: Bool {
        state.withLock { $0.closed }
    }

    // MARK: - Events

    /// Register a handler for status changes.
    ///
    /// Keep the returned ``Subscription``: it cancels when released, so a handler
    /// whose token is discarded stops firing immediately.
    public func onStatus(_ handler: @escaping @Sendable (ReactorStatus) -> Void) -> Subscription {
        let id = UUID()
        state.withLock { $0.statusHandlers[id] = handler }
        return Subscription { [weak self] in
            self?.state.withLock { $0.statusHandlers[id] = nil }
        }
    }

    /// Register a handler for errors the session reports.
    ///
    /// The same ``ReactorError`` a failed call throws — one type, so a 401
    /// reported here and a 401 thrown by ``connect(sessionID:connectionID:)``
    /// cannot disagree about what happened.
    public func onError(_ handler: @escaping @Sendable (ReactorError) -> Void) -> Subscription {
        let id = UUID()
        state.withLock { $0.errorHandlers[id] = handler }
        return Subscription { [weak self] in
            self?.state.withLock { $0.errorHandlers[id] = nil }
        }
    }

    /// Status changes, as a stream, for callers who prefer `for await`.
    ///
    /// Buffers the newest value only: a consumer that falls behind on a
    /// low-rate event wants the current status, not a backlog of old ones.
    public var statusUpdates: AsyncStream<ReactorStatus> {
        AsyncStream(bufferingPolicy: .bufferingNewest(1)) { continuation in
            let subscription = onStatus { continuation.yield($0) }
            continuation.onTermination = { _ in subscription.cancel() }
        }
    }

    /// Errors, as a stream.
    ///
    /// Buffers a short backlog rather than the newest only: unlike a status,
    /// each error is its own event and dropping one loses information.
    public var errors: AsyncStream<ReactorError> {
        AsyncStream(bufferingPolicy: .bufferingNewest(16)) { continuation in
            let subscription = onError { continuation.yield($0) }
            continuation.onTermination = { _ in subscription.cancel() }
        }
    }

    // MARK: - Internals reached from the trampolines

    /// Deliver a status the library reported. Called on an FFI thread.
    func deliver(status text: String) {
        let status = ReactorStatus(ffiValue: text)

        // Before any handler runs, and whether or not anyone is listening: a
        // reconnect resumes recvonly tracks and nothing else, so a slot
        // published before one is not published after it. Remembering otherwise
        // is a caller pushing at 30fps into a slot with no sender behind it.
        if status != .ready {
            clearPublishStates()
        }

        let handlers = state.withLock { Array($0.statusHandlers.values) }
        guard !handlers.isEmpty else { return }
        dispatcher.post {
            for handler in handlers { handler(status) }
        }
    }

    /// Deliver an error the library reported. Called on an FFI thread.
    func deliver(errorPayload payload: String?) {
        let handlers = state.withLock { Array($0.errorHandlers.values) }
        guard !handlers.isEmpty else { return }
        // Decoded here, on the library's thread, while the payload is still
        // borrowed — the handlers run later and get a value.
        let error = ReactorError.decode(payload: payload)
        dispatcher.post {
            for handler in handlers { handler(error) }
        }
    }

    /// Run `work` on the event queue: control events never run on the thread
    /// the library called on.
    func dispatch(_ work: @escaping @Sendable () -> Void) {
        dispatcher.post(work)
    }

    /// Drop a completion that has been answered.
    func forget(_ operation: any PendingOperation) {
        state.withLock { $0.pending[ObjectIdentifier(operation)] = nil }
    }

    /// The live handle, or a refusal naming what the caller tried to do.
    func requireOpenHandle(method: String, track name: String) throws -> OpaquePointer {
        guard let handle = state.withLock({ $0.closed ? nil : $0.handle }) else {
            throw ReactorError(
                .invalidState,
                "the client is closed, so \(method) on '\(name)' cannot run.",
                operation: method)
        }
        return handle
    }

    // MARK: - Calling the library

    /// Run one async FFI operation and wait for its completion.
    func perform(
        _ operation: String,
        _ call: @escaping (OpaquePointer, reactor_completion_fn, UnsafeMutableRawPointer) -> Void
    ) async throws -> String? {
        try await perform(
            PendingCompletion<String?>(operation: operation, owner: self),
            completion: completionTrampoline, call)
    }

    /// Run one async FFI operation whose completion `pending` settles, handing
    /// the library `completion` as the C callback and `pending` as its userdata.
    ///
    /// The one path every operation takes — whatever its completion's C type —
    /// so registration, the barrier and the closed-client refusal are written
    /// once.
    func perform<Value: Sendable, Completion>(
        _ pending: PendingCompletion<Value>,
        completion: Completion,
        _ call: @escaping (OpaquePointer, Completion, UnsafeMutableRawPointer) -> Void
    ) async throws -> Value {
        let operation = pending.operation

        return try await withCheckedThrowingContinuation { continuation in
            // Attached before the call, or a completion that fires immediately
            // would find nothing to settle.
            pending.attach(continuation)

            // Registration and the FFI entry happen under one barrier: a close()
            // either finds this operation and abandons it, or has not started —
            // it can no longer destroy the handle in between and leave the call
            // holding a freed pointer.
            let started = withHandle(else: false) { handle in
                state.withLock { $0.pending[ObjectIdentifier(pending)] = pending }
                let userdata = Unmanaged.passRetained(pending).toOpaque()
                pending.retainedByFFI()
                call(handle, completion, userdata)
                return true
            }

            guard !started else { return }
            pending.abandon(
                ReactorError(
                    .invalidState,
                    "the client is closed, so \(operation) cannot run. Create a new Reactor.",
                    operation: operation))
        }
    }
}

// MARK: - Trampolines

// The C functions the library calls. File-scope `let`s because they capture
// nothing, which is what lets them be `@convention(c)` pointers at all — and
// everything they need arrives through `userdata`, which holds the client
// **weakly**.

private let statusTrampoline: reactor_on_status_fn = { status, userdata in
    // Copied before returning: the string is valid only for this call.
    guard let text = String(borrowing: status) else { return }
    CallbackContext.from(userdata)?.client?.deliver(status: text)
}

private let errorTrampoline: reactor_on_error_fn = { errorJSON, userdata in
    let payload = String(borrowing: errorJSON)
    CallbackContext.from(userdata)?.client?.deliver(errorPayload: payload)
}

/// Call `body` with a C string for `value`, or with `nil`.
///
/// `withCString` has no optional form, and the alternative — building a
/// `strdup`ed copy — would be an allocation to free on every path out.
func withOptionalCString<Result>(
    _ value: String?,
    _ body: (UnsafePointer<CChar>?) -> Result
) -> Result {
    guard let value else { return body(nil) }
    return value.withCString(body)
}
