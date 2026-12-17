package inc.reactor.sdk.android

import inc.reactor.sdk.android.internal.ErrorPayloads
import java.io.Closeable
import java.nio.ByteBuffer

/**
 * A stream on one input track: a run of frames with a start and an end, sent on the data channel
 * as fast as you have them. Obtain one from [Track.openStream].
 *
 * Experimental: may change in a minor release.
 *
 * One reply of speech is the case it is for: a talking-avatar model starts rendering it before the
 * whole reply has arrived. The model reads every frame tagged with the stream's [id], then an end
 * frame, so it never has to guess where a reply stops from silence.
 *
 * ```kotlin
 * reactor.track("agent_audio").openStream().use { reply ->
 *     for (chunk in tts.synthesize(text)) {          // direct ByteBuffers of int16 PCM
 *         reply.write(chunk, chunk.remaining() / 2, sampleRate = 24_000, channels = 1)
 *     }
 *     reply.end()
 * }
 * ```
 *
 * The first [write] starts the stream, and an audio stream's format — its sample rate and channel
 * count — holds for every later write. [end] ends it, and so does its connection closing: after a
 * reconnect every write throws [InvalidStateException], so open a new stream. A write that fails
 * throws and sends nothing.
 *
 * When the runtime refuses the stream (a fifth stream open on the track, or a track another client
 * holds), the `errors` flow delivers a [StreamRefusedException] naming the stream's [id], and every
 * later [write] and [end] throws it.
 *
 * [close] releases the native stream, ending it first, best effort, when it sent frames and has not
 * ended. Close every stream you open — `use { }` does — because one that is never closed keeps its
 * native memory for the life of the process. A closed stream throws [InvalidStateException].
 *
 * Safe to use from any thread: calls are taken one at a time, and [close] waits for a call in
 * progress.
 */
public class TrackStream internal constructor(
    private val native: StreamHandle,
    /** The input track this stream feeds. */
    public val trackName: String,
    private val kind: TrackKind,
) : Closeable {
    /** The stream's id, as the model reads it in each frame's metadata and a [StreamRefusedException] names it. */
    public val id: String = native.id

    /** Held across every native call and across [close], so the stream is never freed while in use. */
    private val lock = Any()

    /** Under [lock]. */
    private var closed = false

    /**
     * Send interleaved signed 16-bit PCM, at once. Its frames reach the model tagged with this
     * stream's [id].
     *
     * The runtime mixes it to mono and resamples it to the track's rate. A piece larger than one
     * data-channel message is sent as several.
     *
     * @param pcm a **direct** [ByteBuffer] with exactly `samplesPerChannel * channels * 2` bytes
     *   remaining, read from its current position, which must be even.
     * @param samplesPerChannel frames per channel, **not** total samples.
     * @param sampleRate 8000 to 192000 Hz. The first write fixes it for the stream.
     * @param channels 1 to 8. The first write fixes it for the stream.
     * @throws InvalidStateException on a video track's stream; for a rate or channel count out of
     *   range or different from the first write's; for a stream that has ended, was closed, or
     *   whose connection closed.
     * @throws BadRequestException when the counts are not positive or the buffer does not hold
     *   exactly what they describe.
     * @throws IllegalArgumentException for a buffer that is not direct.
     * @throws StreamRefusedException when the runtime refused the stream.
     * @throws DisconnectedException while the session is not ready.
     */
    public fun write(
        pcm: ByteBuffer,
        samplesPerChannel: Int,
        sampleRate: Int,
        channels: Int,
    ) {
        requireKind(TrackKind.AUDIO, "write(pixels, width, height)")
        // Checked here because the native layer takes every count as unsigned and reads exactly
        // what they describe: a negative count, or a buffer shorter than they say, reads past it.
        if (samplesPerChannel <= 0 || channels <= 0) {
            throw badRequest(
                "was given $samplesPerChannel samples per channel x $channels channel(s); both must be positive.",
            )
        }
        val expected = samplesPerChannel.toLong() * channels.toLong() * 2L
        if (pcm.remaining().toLong() != expected) {
            throw badRequest(
                "was given ${pcm.remaining()} bytes for $samplesPerChannel samples per channel x " +
                    "$channels channel(s) of 16-bit PCM, which needs exactly $expected.",
            )
        }
        require(pcm.isDirect) {
            "TrackStream.write needs a direct ByteBuffer — ByteBuffer.allocateDirect(), not allocate()"
        }
        // The native side reads the samples as 16-bit values straight from the slice's address,
        // which an odd position would leave misaligned.
        if (pcm.position() % 2 != 0) {
            throw badRequest(
                "was given PCM at byte position ${pcm.position()}; 16-bit samples must start at an even position.",
            )
        }
        val slice = pcm.slice()
        call("write") { native.writeAudio(slice, samplesPerChannel, sampleRate, channels) }
    }

    /**
     * Send one BGRA picture, at once, stamped with [captureTimeUs] when it is given.
     *
     * The model reads it as an `(height, width, 3)` RGB array with the stream's metadata; a
     * stream's frames carry no tag of their own. A picture is sent in one data-channel message and
     * cannot be split.
     *
     * @param pixels a **direct** [ByteBuffer] with exactly `width * height * 4` bytes remaining,
     *   read from its current position.
     * @param captureTimeUs when the picture was captured, in microseconds on your own clock. Pass
     *   it by name: a bare integer literal in its place selects the audio overload.
     * @throws InvalidStateException on an audio track's stream, and for a stream that has ended,
     *   was closed, or whose connection closed.
     * @throws BadRequestException when a dimension is not positive or the buffer does not hold
     *   exactly `width * height * 4` bytes.
     * @throws IllegalArgumentException for a buffer that is not direct.
     * @throws MessageTooLargeException for a picture larger than one data-channel message.
     * @throws StreamRefusedException when the runtime refused the stream.
     * @throws DisconnectedException while the session is not ready.
     */
    public fun write(
        pixels: ByteBuffer,
        width: Int,
        height: Int,
        captureTimeUs: Long? = null,
    ) {
        requireKind(TrackKind.VIDEO, "write(pcm, samplesPerChannel, sampleRate, channels)")
        // Positive first: the native layer takes both as unsigned, so -1 x -1 would pass the
        // length check below with a 4-byte buffer.
        if (width <= 0 || height <= 0) {
            throw badRequest("was given a ${width}x$height picture; both dimensions must be positive.")
        }
        val expected = width.toLong() * height.toLong() * 4L
        if (pixels.remaining().toLong() != expected) {
            throw badRequest(
                "was given ${pixels.remaining()} bytes for a ${width}x$height BGRA picture, " +
                    "which needs exactly $expected.",
            )
        }
        require(pixels.isDirect) {
            "TrackStream.write needs a direct ByteBuffer — ByteBuffer.allocateDirect(), not allocate()"
        }
        // A slice, because the native side reads from the buffer's base address.
        val slice = pixels.slice()
        call("write") { native.writeVideo(slice, width, height, captureTimeUs) }
    }

    /**
     * End the stream: the model reads its end frame after its last one.
     *
     * A stream that sent nothing, or has ended, returns and sends nothing.
     *
     * @throws InvalidStateException for a closed stream.
     * @throws StreamRefusedException when the runtime refused the stream.
     * @throws DisconnectedException while the session is not ready; the stream stays open, so
     *   [end] can be called again.
     */
    public fun end() {
        call("end") { native.end() }
    }

    /**
     * Release the stream, ending it first, best effort, when it sent frames and has not ended.
     * Closing a closed stream does nothing.
     */
    override fun close() {
        synchronized(lock) {
            if (closed) return
            closed = true
            native.free()
        }
    }

    override fun toString(): String {
        val state = if (synchronized(lock) { closed }) "closed" else "open"
        return "TrackStream($id on $trackName, $state)"
    }

    /** Run one native call under the lock, and throw the error it returned. */
    private inline fun call(
        operation: String,
        block: () -> String?,
    ) {
        val error =
            synchronized(lock) {
                if (closed) {
                    throw ErrorCode.toException(
                        wire = "INVALID_STATE",
                        message = "Stream '$id' on '$trackName' is closed. Open a new one with openStream().",
                        operation = operation,
                    )
                }
                block()
            }
        if (error != null) throw ErrorPayloads.toException(error, operation)
    }

    private fun requireKind(
        expected: TrackKind,
        instead: String,
    ) {
        if (kind != expected) {
            throw ErrorCode.toException(
                wire = "INVALID_STATE",
                message =
                    "Stream '$id' feeds '$trackName', which carries ${kind.wire}, not ${expected.wire} — " +
                        "write it with $instead.",
                operation = "write",
            )
        }
    }

    private fun badRequest(what: String) =
        ErrorCode.toException(wire = "BAD_REQUEST", message = "Stream '$id' on '$trackName' $what", operation = "write")
}

/**
 * What a [TrackStream] needs from the native stream under it. Kept narrow so streams are testable
 * alone.
 *
 * Every call is synchronous and answers like an unpublish: null on success, the error payload on
 * failure. [TrackStream] calls [free] once, and no other call after it.
 */
internal interface StreamHandle {
    val id: String

    fun writeAudio(
        pcm: ByteBuffer,
        samplesPerChannel: Int,
        sampleRate: Int,
        channels: Int,
    ): String?

    fun writeVideo(
        pixels: ByteBuffer,
        width: Int,
        height: Int,
        captureTimeUs: Long?,
    ): String?

    fun end(): String?

    fun free()
}
