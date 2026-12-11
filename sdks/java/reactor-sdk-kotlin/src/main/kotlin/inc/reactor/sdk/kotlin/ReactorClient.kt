package inc.reactor.sdk.kotlin

import inc.reactor.sdk.Clip
import inc.reactor.sdk.ClipProgress
import inc.reactor.sdk.CommandReply
import inc.reactor.sdk.ConnectionStatus
import inc.reactor.sdk.DownloadedClip
import inc.reactor.sdk.FileRef
import inc.reactor.sdk.Generation
import inc.reactor.sdk.JsonValue
import inc.reactor.sdk.Reactor
import inc.reactor.sdk.ReactorOptions
import inc.reactor.sdk.Stats
import inc.reactor.sdk.StepCodec
import inc.reactor.sdk.StepCommand
import inc.reactor.sdk.StepInput
import inc.reactor.sdk.StepResult
import java.nio.file.Path
import kotlinx.coroutines.future.await

/**
 * The Reactor client, with `suspend` where the Java client returns a `CompletableFuture`.
 *
 * A facade over [Reactor] and nothing more. It holds no native symbol, opens no handle of its own
 * and adds no path to the FFI boundary — every method here forwards to the one below it, which is
 * what keeps the two from being two bindings that can disagree. The Java client is [java], for
 * anything this has not been given a Kotlin shape.
 *
 * ```kotlin
 * ReactorClient.open(reactorOptions(apiUrl, "reactor/echo") { jwt(token) }).use { client ->
 *     client.connect()
 *     client.track("output").onVideoFrame { frame -> render(frame) }
 * }
 * ```
 *
 * ### Cancellation
 *
 * Cancelling a coroutine that is awaiting one of these cancels **the await, not the operation**.
 * The native call is already in flight and has no way to be recalled; what the FFI answers is then
 * dropped. A command whose caller walked away still reached the model.
 */
public class ReactorClient(
    /** The Java client underneath. Everything here forwards to it. */
    public val java: Reactor
) : AutoCloseable {

    public companion object {

        /**
         * Opens a client.
         *
         * @param options what to connect to
         * @return a client the caller closes
         */
        public fun open(options: ReactorOptions): ReactorClient =
            ReactorClient(Reactor.open(options))

        /**
         * Exchanges an API key for a session token.
         *
         * @param apiUrl the platform
         * @param apiKey the key
         * @return the token
         */
        public suspend fun fetchJwt(apiUrl: String, apiKey: String): String =
            Reactor.fetchJwt(apiUrl, apiKey).await()

        /**
         * Exchanges an API key for a scoped token.
         *
         * @param apiUrl the platform
         * @param apiKey the key
         * @param options what to scope the token to, or null for everything the key allows. An
         *   unrecognised key in here is an error rather than ignored: dropping a misspelt `models`
         *   in silence would mint exactly the unscoped token the caller was avoiding
         * @param local whether to accept a dev coordinator's certificate
         * @return the token
         */
        public suspend fun fetchJwt(
            apiUrl: String,
            apiKey: String,
            options: JsonValue?,
            local: Boolean = false,
        ): String = Reactor.fetchJwt(apiUrl, apiKey, options, local).await()

        /**
         * Exchanges an API key for a scoped token, sending extra HTTP headers on the exchange.
         *
         * @param apiUrl the platform
         * @param apiKey the key
         * @param options what to scope the token to, or null for everything the key allows
         * @param extraHeaders headers to send on the exchange, after the SDK's own. The SDK's own
         *   header names are reserved, and a reserved name fails the call. Replaces an
         *   `extra_headers` entry in [options]; an empty map leaves [options] as given
         * @param local whether to accept a dev coordinator's certificate
         * @return the token
         * @throws IllegalArgumentException when [extraHeaders] is not empty and [options] is not a
         *   JSON object
         */
        public suspend fun fetchJwt(
            apiUrl: String,
            apiKey: String,
            options: JsonValue?,
            extraHeaders: Map<String, String>,
            local: Boolean = false,
        ): String = Reactor.fetchJwt(apiUrl, apiKey, options, extraHeaders, local).await()
    }

    /** Connects, and settles once the session is ready. */
    public suspend fun connect(): Unit = java.connect().await().let {}

    /**
     * Rejoins a session that already exists.
     *
     * @param sessionId the session to rejoin
     * @param connectionId which connection within it, or null for a new one
     */
    public suspend fun connect(sessionId: String, connectionId: Int? = null): Unit =
        java.connect(sessionId, connectionId).await().let {}

    /** Leaves the session without closing the client. */
    public suspend fun disconnect(): Unit = java.disconnect().await().let {}

    /** Reconnects to the same session. */
    public suspend fun reconnect(): Unit = java.reconnect().await().let {}

    /** Where the connection currently is. */
    public val status: ConnectionStatus
        get() = java.status()

    /** The session this client is in, or null before one exists. */
    public val sessionId: String?
        get() = java.sessionId().orElse(null)

    /** Every track the session declared, in the order it declared them. */
    public val tracks: List<ReactorTrack>
        get() = java.tracks().map(::ReactorTrack)

    /**
     * One track by name.
     *
     * @param name as the session declared it
     * @return the track
     * @throws inc.reactor.sdk.ReactorException when the session declared no such name
     */
    public fun track(name: String): ReactorTrack = ReactorTrack(java.track(name))

    // ── Commands, messages and uploads ──────────────────────────────────────

    /**
     * Sends a command to the model.
     *
     * @param name the command
     * @param args its arguments, or null for a command that takes none
     * @return the model's reply, or null when it answered without one
     */
    public suspend fun sendCommand(name: String, args: JsonValue? = null): CommandReply? =
        (if (args == null) java.sendCommand(name) else java.sendCommand(name, args))
            .await()
            .orElse(null)

    /**
     * Sends a command that refers to files the platform is already holding.
     *
     * @param name the command
     * @param args its other arguments
     * @param uploads what [uploadFile] and [uploadBytes] returned, keyed by the parameter each one
     *   fills
     * @return the model's reply, or null when it answered without one
     */
    public suspend fun sendCommand(
        name: String,
        args: JsonValue,
        uploads: Map<String, FileRef>,
    ): CommandReply? = java.sendCommand(name, args, uploads).await().orElse(null)

    /**
     * Uploads a file for a command to refer to.
     *
     * @param path the file
     * @return a reference a command argument can carry
     */
    public suspend fun uploadFile(path: Path): FileRef = java.uploadFile(path).await()

    /**
     * Uploads bytes already in memory.
     *
     * @param data the bytes
     * @param name what to call them
     * @param mimeType what they are
     * @return a reference a command argument can carry
     */
    public suspend fun uploadBytes(data: ByteArray, name: String, mimeType: String): FileRef =
        java.uploadBytes(data, name, mimeType).await()

    /** The schema of the commands this model accepts. */
    public suspend fun requestSchema(): JsonValue = java.requestSchema().await()

    /** What the platform reports about this session. */
    public suspend fun getStats(): Stats = java.getStats().await()

    // ── Stepped generation ──────────────────────────────────────────────────

    /** How this client's sessions generate, as [ReactorOptions.Builder.generation] set it. */
    public val generation: Generation
        get() = java.generation()

    /**
     * Runs one step of a stepped session and returns what it produced.
     *
     * The runtime applies, in order: [state] (each key as the model's `set_<key>` command), then
     * [commands], then any input frames the step carries, and then generates. In a stepped session
     * [ReactorTrack.pushFrame] sends a frame to the runtime at once, ahead of the next step, once
     * the session is ready and the runtime takes pushed frames, and buffers it for the next step
     * otherwise. A request that fails the runtime's check changes nothing. Past that check these
     * are separate calls: a call whose handler fails leaves the calls before it applied, and when
     * the model's `process_input()` turns the step down, the state keys and commands the step
     * carried stay applied, and its frames stay buffered on the model's input tracks, where the
     * next step can read them. Don't resend them. Both parameters are optional; `step()` with
     * neither runs on the model's current state.
     *
     * A step the model reported as failed still returns, with [StepResult.error] saying why; only a
     * refused step throws. [StepResult.files] names the files the model kept with the step.
     *
     * ```kotlin
     * val client = ReactorClient.open(reactorOptions(apiUrl, "owner/model") {
     *     apiKey(key)
     *     generation(Generation.STEPPED)
     * })
     * client.connect()
     * val result = client.step(
     *     state = JsonValue.`object`().put("prompt", "a red fox").build(),
     *     commands = listOf(StepCommand.of("advance")),
     * )
     * result.track("main_video").frames().forEach { show(it.data(), it.shape()) }
     * ```
     *
     * [media] gives the step input frames of its own, by input track name, after the ones pushed to
     * that track since the previous step: an [inc.reactor.sdk.EncodedFrame], which goes as it is
     * and is decoded by the runtime, or a raw [StepInput.video] or [StepInput.audio]. It is the
     * same as pushing them just before the step, so each track must be published first. They go all
     * or nothing: none is pushed until [state] is known to be well formed, the session is ready and
     * every frame has been checked, so a bad track or frame anywhere in [media] fails the step
     * before any of it is pushed, leaving the buffer as it was. A session that leaves ready once
     * the media is in has the step refused and keeps the frames for the next one.
     *
     * ```kotlin
     * val frames = window.map { EncodedFrame.h264(it, 1280, 720) } // keyframe first
     * val result = client.step(media = mapOf("webcam" to frames))
     * ```
     *
     * Cancelling the await does not recall the step: once sent, the runtime runs it and its input
     * frames are spent.
     *
     * @param state the model's state fields as a JSON object, or null to change none
     * @param commands what to run after the state, in order
     * @param media input frames by track name
     * @return the step's result, copied onto the heap
     * @throws inc.reactor.sdk.StepRefusedException when the runtime or the model turns the step
     *   down; a request that fails the runtime's check changes nothing, one the model's
     *   `process_input()` turns down keeps its state keys and commands applied and its frames
     *   buffered on the input tracks for the next step, and its `entry()` names the part at fault
     * @throws inc.reactor.sdk.StepNotReadyException when the session cannot take a step yet; the
     *   step did not run
     * @throws inc.reactor.sdk.StepCommandFailedException when one of its state keys or commands
     *   failed; the step did not run, the calls before it stay applied, and its `entry()` and
     *   `commandCode()` name the call and the code its handler raised
     * @throws inc.reactor.sdk.StepSessionEndedException when the session ended before its result
     *   came; whether it ran is unknown
     * @throws inc.reactor.sdk.StepResultTooLargeException when its output does not fit in a message
     * @throws inc.reactor.sdk.MessageTooLargeException when the request does not; nothing was sent,
     *   and the step's input frames are dropped from the SDK's local buffer with it
     */
    public suspend fun step(
        state: JsonValue? = null,
        commands: List<StepCommand> = emptyList(),
        media: Map<String, List<StepInput>> = emptyMap(),
    ): StepResult = java.step(state, commands, media).await()

    // The 1.3.0 signature, kept in the bytecode so a caller compiled against it still links:
    // adding `media` changed the JVM signature of `step` and of its defaults stub. Hidden, so it
    // takes no part in overload resolution and `step()` still means the one above.
    @Deprecated("Kept for binary compatibility", level = DeprecationLevel.HIDDEN)
    public suspend fun step(
        state: JsonValue? = null,
        commands: List<StepCommand> = emptyList(),
    ): StepResult = java.step(state, commands).await()

    /**
     * Drops every input frame still buffered for the next step. Frames already sent to the runtime
     * are not recalled. A no-op on a streamed client.
     */
    public fun clearStepInputs(): Unit = java.clearStepInputs()

    /**
     * Chooses the codecs a stepped session carries its video step frames in, most preferred first.
     *
     * Null goes back to the default (H.264, VP9, AV1, VP8). An empty list for the whole session
     * turns encoding off, so every frame travels raw; with a [track], the list applies to that
     * track only, and an empty one there goes back to the session's order. The list is an order,
     * not a limit: the codecs it leaves out follow it, so a runtime without the preferred ones
     * takes another. Of those, the ones this machine can encode (input tracks) or decode (output
     * tracks) are offered, and the runtime takes per track the first it shares; a track they share
     * no codec for stays raw.
     *
     * ```kotlin
     * client.setCodecPreference(listOf(StepCodec.VP9, StepCodec.H264))
     * client.setCodecPreference(emptyList())                 // raw frames
     * client.setCodecPreference(listOf(StepCodec.AV1), track = "main_video")
     * ```
     *
     * Whatever the codec, pushed frames and step results stay RGB: the encoding is between this
     * client and the runtime. Callable before [connect] or during a session; it takes effect on the
     * next connection or reconnect, and the live connection keeps what it negotiated (see
     * [stepFrameEncodings]).
     *
     * @param codecs most preferred first; null for the default; empty to turn encoding off
     * @param track the track it applies to, or null for every track
     * @throws IllegalArgumentException when [track] is empty
     * @throws inc.reactor.sdk.ReactorException the native library's refusal, typed by its code
     */
    public fun setCodecPreference(codecs: List<StepCodec>?, track: String? = null): Unit =
        java.setCodecPreference(codecs, track)

    /**
     * How each track's step frames travel on this connection, by track name: `"h264"`, `"vp9"`,
     * `"av1"` or `"vp8"` for an encoded video track, `"raw"` for the rest. Empty outside a
     * connected stepped session, and with a native library too old to say.
     */
    public val stepFrameEncodings: Map<String, String>
        get() = java.stepFrameEncodings()

    // ── Recording ───────────────────────────────────────────────────────────

    /**
     * Asks for a clip of what has been generated.
     *
     * @param durationSeconds how far back to take
     * @return the clip, once the platform has it
     */
    public suspend fun requestClip(durationSeconds: Double): Clip =
        java.requestClip(durationSeconds).await()

    /** Asks for the whole session so far. */
    public suspend fun requestRecording(): Clip = java.requestRecording().await()

    /**
     * Downloads a clip.
     *
     * A download outlives the client that started it, as the FFI documents. Closing this client
     * while one is in flight settles the caller rather than leaving it waiting, and says the file
     * may still arrive.
     *
     * @param clip what to download
     * @param destination where to write it
     * @param onProgress told how many segments have been written, or null
     * @param readyTimeoutSeconds how long to wait past the clip's own prediction, measured from
     *   there rather than from now. Negative waits as long as the session lives, which is the
     *   default: a model generating slower than real time reaches its last chunk later than any
     *   fixed number would allow for, and once the session is gone a "not ready" is permanent
     * @return where it landed, and how large it was
     */
    public suspend fun downloadClip(
        clip: Clip,
        destination: Path,
        onProgress: ClipProgress? = null,
        readyTimeoutSeconds: Double = -1.0,
    ): DownloadedClip =
        java.downloadClip(clip, destination, readyTimeoutSeconds, onProgress).await()

    /**
     * The engine's own clock.
     *
     * Capture times passed to [ReactorTrack.pushFrame] are compared against this rather than
     * against `System.currentTimeMillis()`. It is not a position in the generated media: a caller
     * tracking recording progress wants neither this nor a wall clock.
     */
    public val timeMicros: Long
        get() = java.timeMicros()

    /**
     * Asks the platform for a different bitrate.
     *
     * @param minBps the floor
     * @param startBps where to start
     * @param maxBps the ceiling
     */
    public suspend fun setBitrate(minBps: Int, startBps: Int, maxBps: Int): Unit =
        java.setBitrate(minBps, startBps, maxBps).await().let {}

    /** Whether this client has been closed. */
    public val isClosed: Boolean
        get() = java.isClosed()

    override fun close(): Unit = java.close()

    override fun toString(): String = "ReactorClient(${java})"
}
