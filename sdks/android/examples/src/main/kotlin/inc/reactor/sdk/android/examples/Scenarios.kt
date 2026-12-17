package inc.reactor.sdk.android.examples

import android.graphics.Bitmap
import android.graphics.Color
import inc.reactor.sdk.android.ConnectionStatus
import inc.reactor.sdk.android.Generation
import inc.reactor.sdk.android.Reactor
import inc.reactor.sdk.android.TrackDirection
import inc.reactor.sdk.android.TrackKind
import inc.reactor.sdk.android.VideoFrame
import kotlinx.coroutines.coroutineScope
import kotlinx.coroutines.delay
import kotlinx.coroutines.flow.first
import kotlinx.coroutines.launch
import java.io.ByteArrayOutputStream
import java.io.File
import java.nio.ByteBuffer
import java.nio.ByteOrder
import java.util.concurrent.atomic.AtomicInteger
import kotlin.math.PI
import kotlin.math.sin

/**
 * The scenarios, numbered as `sdks/python/examples/`.
 *
 * These are **parity requirements, not documentation**: an example missing from a binding is a
 * code path that binding has never run, and every bug this set has caught was caught by an
 * example and by no unit test — because a unit test agrees with the fixture you wrote for it.
 *
 * Each teaches exactly one thing, and each spells out the minimum its model needs at the top.
 * "The minimum" is per model and not optional: Helios stays silent until `set_prompt` and then
 * `start`; X2 needs a prompt but no start. That is the first place to look when nothing arrives.
 *
 * Model names are `owner/name` throughout. A bare name resolves under `reactor/`, so it works by
 * luck of ownership and answers 403 for anyone else's model.
 */
public object Scenarios {
    public const val HELIOS: String = "reactor/helios"
    public const val X2: String = "xmax/x2"

    private const val PROMPT = "a forest at dawn, sunbeams through the canopy"
    private const val OUTPUT_TRACK = "main_video"

    /**
     * The model 09 runs against, passed at install time: it needs one with stepped generation.
     * Declared before [all], which reads it — an object's properties initialise in order.
     */
    private val steppedModel: String? = BuildConfig.REACTOR_STEPPED_MODEL.takeIf { it.isNotBlank() }

    /** The model 10 streams into, passed at install time: it needs an input audio track. */
    private val streamModel: String? = BuildConfig.REACTOR_STREAM_MODEL.takeIf { it.isNotBlank() }

    public data class Scenario(
        val number: String,
        val title: String,
        val model: String,
        val run: suspend (apiKey: String, log: Log, sink: FrameSink?) -> Unit,
    )

    public val all: List<Scenario> =
        listOf(
            Scenario("01", "Connect and receive", HELIOS, ::connectAndReceive),
            Scenario("02", "Upload an image", HELIOS, ::uploadImage),
            Scenario("03", "Pause and resume", HELIOS, ::pauseAndResume),
            Scenario("04", "Publish a track", X2, ::publishTrack),
            Scenario("05", "Two clients, one session", HELIOS, ::multiConnection),
            Scenario("06", "Record and download a clip", HELIOS, ::recordClip),
            Scenario("07", "Read the frame trailer", HELIOS, ::frameMetadata),
            Scenario("09", "Step a stepped session", steppedModel ?: "set -PreactorSteppedModel", ::steppedGeneration),
            Scenario("10", "Stream audio", streamModel ?: "set -PreactorStreamModel", ::streamAudio),
        )

    /**
     * 01 · Connect, send the model's first command, read the reply, count frames.
     *
     * The baseline the rest build on. What it teaches beyond "it connects" is that **nothing
     * arrives until the model's own minimum is met, and that minimum is per model** — Helios
     * emits no frames at all until it has a prompt and a `start`.
     */
    private suspend fun connectAndReceive(
        apiKey: String,
        log: Log,
        sink: FrameSink?,
    ) {
        withReactor(HELIOS, apiKey, log) { reactor ->
            reactor.status.first { it == ConnectionStatus.READY }
            reactor.track(OUTPUT_TRACK).onFrame(countFrames(log, sink))

            // The reply is read, not fire-and-forgotten: a command that failed says so here.
            val prompt = reactor.sendCommand("set_prompt", """{"prompt":"$PROMPT"}""")
            log("set_prompt → ${prompt.type ?: "acknowledged"}")
            reactor.sendCommand("start")
            log("started — frames should begin now")

            delay(15_000)
        }
    }

    /**
     * 02 · Upload a file and pass the `FileRef` into a command.
     *
     * The upload and the command are separate steps on purpose: the platform accepts the bytes
     * once, and the reference is what the model receives.
     */
    private suspend fun uploadImage(
        apiKey: String,
        log: Log,
        sink: FrameSink?,
    ) {
        withReactor(HELIOS, apiKey, log) { reactor ->
            reactor.status.first { it == ConnectionStatus.READY }
            reactor.track(OUTPUT_TRACK).onFrame(countFrames(log, sink))

            // A real app would take this from a picker — see uploadContent for a content:// URI.
            val ref = reactor.uploadBytes(gradientPng(256, 256), name = "reference.png", mimeType = "image/png")
            log("uploaded ${ref.name} as ${ref.uploadId} (${ref.size} bytes, ${ref.mimeType})")

            // Helios takes the prompt and the image together, through set_conditioning, so that
            // start cannot observe a half-set session. The reference fills the `image` parameter.
            val conditioning =
                reactor.sendCommand(
                    "set_conditioning",
                    args = """{"prompt":"$PROMPT"}""",
                    uploads = """{"image": {"upload_id":"${ref.uploadId}","name":"${ref.name}",
                        "mime_type":"${ref.mimeType}","size":${ref.size}}}""",
                )
            log("set_conditioning → ${conditioning.type ?: "acknowledged"}")
            reactor.sendCommand("start")
            delay(10_000)
        }
    }

    /**
     * 03 · Pause and resume a track.
     *
     * Nothing is generated while paused, and the only way to see that is a frame count that stops
     * moving — a paused video track shows a frozen frame, not a black one, so the screen looks
     * much the same either way.
     */
    private suspend fun pauseAndResume(
        apiKey: String,
        log: Log,
        sink: FrameSink?,
    ) {
        withReactor(HELIOS, apiKey, log) { reactor ->
            reactor.status.first { it == ConnectionStatus.READY }
            // Atomic: onFrame runs on the FFI thread, and the count is read from this one.
            val frames = AtomicInteger()
            val track = reactor.track(OUTPUT_TRACK)
            track.onFrame { frame: VideoFrame ->
                frames.incrementAndGet()
                sink?.render(frame)
            }

            reactor.sendCommand("set_prompt", """{"prompt":"$PROMPT"}""")
            reactor.sendCommand("start")
            delay(5_000)

            // Counted once the pause has been answered: frames still arriving while it is in
            // flight are legitimate, and counting them as arrivals while paused would make a
            // working pause look broken.
            track.pause()
            val paused = frames.get()
            log("paused at $paused frames")
            delay(3_000)
            log("after 3s paused: ${frames.get()} frames (expect no change)")

            track.resume()
            log("resumed")
            delay(5_000)
            log("after resuming: ${frames.get()} frames")
        }
    }

    /**
     * 04 · Publish a track and push tagged frames into it.
     *
     * Publishing is what puts a sender behind the slot — pushing before it completes is dropped
     * by the FFI, which is why this SDK refuses it. X2 edits the live track as soon as it has a
     * prompt, with no `start`.
     */
    private suspend fun publishTrack(
        apiKey: String,
        log: Log,
        sink: FrameSink?,
    ) {
        withReactor(X2, apiKey, log) { reactor ->
            reactor.status.first { it == ConnectionStatus.READY }
            reactor.tracks
                .withKind(TrackKind.VIDEO)
                .withDirection(TrackDirection.RECVONLY)
                .one()
                .onFrame(countFrames(log, sink))

            val input =
                reactor.tracks
                    .withKind(TrackKind.VIDEO)
                    .withDirection(TrackDirection.SENDONLY)
                    .one()
            input.publish()
            log("published '${input.name}'")

            reactor.sendCommand("set_prompt", """{"prompt":"$PROMPT"}""")

            val width = 640
            val height = 480
            val frame = ByteBuffer.allocateDirect(width * height * 4)
            repeat(150) { i ->
                // Something a human can see moving, not an all-zero buffer.
                //
                // This pushed pure black before, and X2 dutifully edited 150 frames of it. The
                // set's own rule is that a frame count is not proof — and a black input gives the
                // model nothing to work with and the reader nothing to judge the result by. A bar
                // that moves across the frame makes "is this scenario working" answerable by
                // looking at the screen.
                drawMovingBar(frame, width, height, step = i)
                // A tag rides with the frame and comes back in the trailer on the far side — see
                // 07. It is dropped unless the peer declared that it reads tags, so tagging is
                // safe whatever the model supports.
                input.pushFrame(frame, width, height, userData = "frame-$i".toByteArray())
                delay(33)
            }
            log("pushed 150 tagged frames carrying a moving bar")
        }
    }

    /**
     * A vertical bar sweeping left to right over a dark background, in BGRA.
     *
     * Deliberately trivial to read on screen: if the far side is echoing or editing what it was
     * sent, the bar is there and moving. A still image would not distinguish "the stream works"
     * from "one frame arrived and the rest were dropped".
     */
    private fun drawMovingBar(
        frame: ByteBuffer,
        width: Int,
        height: Int,
        step: Int,
    ) {
        val barWidth = width / 16
        val barAt = (step * (width / 50)) % width
        frame.clear()
        for (y in 0 until height) {
            for (x in 0 until width) {
                val lit = x >= barAt && x < barAt + barWidth
                // BGRA, which is what the ABI carries.
                frame.put(if (lit) 0xF0.toByte() else 0x10)
                frame.put(if (lit) 0xC0.toByte() else 0x10)
                frame.put(if (lit) 0x40.toByte() else 0x18)
                frame.put(0xFF.toByte())
            }
        }
        frame.rewind()
    }

    /**
     * 05 · Two clients on one session, the second adopting it by id.
     *
     * The observer never creates a session; it joins the creator's. Note that only the creator
     * disconnects — an observer calling disconnect() would end the session for both.
     */
    private suspend fun multiConnection(
        apiKey: String,
        log: Log,
        sink: FrameSink?,
    ) {
        withReactor(HELIOS, apiKey, log) { creator ->
            creator.status.first { it == ConnectionStatus.READY }
            creator.sendCommand("set_prompt", """{"prompt":"$PROMPT"}""")
            creator.sendCommand("start")

            val sessionId = creator.sessionId.first { it != null }!!
            log("creator's session: $sessionId")

            val observer =
                Reactor(
                    inc.reactor.sdk.android
                        .ReactorOptions(apiKey = apiKey),
                )
            try {
                observer.connect(HELIOS, sessionId = sessionId)
                observer.status.first { it == ConnectionStatus.READY }
                log("observer joined the same session")
                observer.track(OUTPUT_TRACK).onFrame(countFrames(log, sink))
                delay(10_000)
            } finally {
                // close() and *not* disconnect(): disconnecting ends the session server-side, and
                // the observer does not own it.
                observer.close()
                log("observer left; the session is still the creator's")
            }
        }
    }

    /**
     * 06 · Request a clip and download it.
     *
     * Readiness is in **media time**: the clip becomes ready because the model keeps generating,
     * so the wait is bounded on the session being alive rather than on a number. A snap clip's
     * window ends at *now*, so its boundary chunk is always the still-open one — waiting before
     * asking moves the target with you.
     */
    private suspend fun recordClip(
        apiKey: String,
        log: Log,
        sink: FrameSink?,
    ) {
        withReactor(HELIOS, apiKey, log) { reactor ->
            reactor.status.first { it == ConnectionStatus.READY }
            reactor.track(OUTPUT_TRACK).onFrame(countFrames(log, sink))
            reactor.sendCommand("set_prompt", """{"prompt":"$PROMPT"}""")
            reactor.sendCommand("start")

            delay(10_000)
            val clip = reactor.requestClip(durationSeconds = 5.0)
            log("clip requested: ${clip.playlistUrl}")

            val out = File.createTempFile("reactor-clip-", ".mp4")
            val downloaded =
                reactor.downloadClip(clip, out) { progress ->
                    log("segments ${progress.done}/${progress.total}")
                }
            log("downloaded ${downloaded.bytes} bytes in ${downloaded.segments} segments")
            log("wrote ${downloaded.path}")
        }
    }

    /**
     * 07 · Read the per-frame trailer: frame id, sender timestamp, `user_data`.
     *
     * **These read zero against a model that attaches no metadata**, which is most of them, and
     * that is the lesson rather than a failure: a tag is dropped unless the far end declared that
     * it reads tags. Run it against a model that tags, or push tagged frames yourself as 04 does.
     *
     * The timestamp is on the *sender's* clock. Differences between stamps from one sender are
     * what it supports; subtracting it from a local clock is meaningless.
     */
    private suspend fun frameMetadata(
        apiKey: String,
        log: Log,
        sink: FrameSink?,
    ) {
        withReactor(HELIOS, apiKey, log) { reactor ->
            reactor.status.first { it == ConnectionStatus.READY }
            // Atomic: onFrame runs on the FFI thread, and the final check reads it from this one.
            val reported = AtomicInteger()
            reactor.track(OUTPUT_TRACK).onFrame { frame: VideoFrame ->
                if (reported.getAndUpdate { if (it < 5) it + 1 else it } < 5) {
                    log(
                        "frame id=${frame.frameId} senderTs=${frame.timestampUs}µs " +
                            "tag=${frame.userData?.size ?: 0} bytes",
                    )
                }
                sink?.render(frame)
            }
            reactor.sendCommand("set_prompt", """{"prompt":"$PROMPT"}""")
            reactor.sendCommand("start")
            delay(12_000)
            if (reported.get() == 0) log("no frames arrived — check the model's minimum")
        }
    }

    /**
     * 09 · Stepped generation — one step at a time instead of a stream.
     *
     * A client created with `generation = Generation.STEPPED` asks for a session that generates
     * only when told to. Each `step()` sends the model's state, a list of commands and every frame
     * pushed since the previous step, and returns what the model produced on each output track —
     * as arrays, not a video stream — plus the names of any files the model kept with the step,
     * and its error when the model reported the step as failed.
     *
     * **Pushing into an input track sends nothing in a stepped session**: the frame waits for the
     * next step. A runtime without stepped generation ignores the request, so `connect()` checks
     * and fails with `GenerationModeMismatchException` rather than leaving this waiting on a
     * stream.
     */
    private suspend fun steppedGeneration(
        apiKey: String,
        log: Log,
        @Suppress("UNUSED_PARAMETER") sink: FrameSink?,
    ) {
        val model =
            steppedModel ?: run {
                log("install with -PreactorSteppedModel=owner/name: a model with stepped generation")
                return
            }
        val inputTrack = BuildConfig.REACTOR_STEPPED_INPUT_TRACK.takeIf { it.isNotBlank() }
        withReactor(model, apiKey, log, generation = Generation.STEPPED) { reactor ->
            val source = inputTrack?.let { reactor.track(it).also { track -> track.publish() } }
            for (seq in 0 until 3) {
                // Buffered, not sent: the step below carries it.
                source?.pushFrame(solidFrame(seq), STEP_WIDTH, STEP_HEIGHT)

                // State on the first step only: the model keeps it until changed.
                val result = reactor.step(state = if (seq == 0) """{"prompt":"$PROMPT"}""" else null)
                log("step ${result.step}: generated in ${"%.3f".format(result.elapsed)} s")
                // A step the model reported as failed still returns; only a refused one throws.
                result.error?.let { why -> log("step ${result.step}: model error: $why") }
                for (file in result.files) {
                    // Named only: fetch the bytes over HTTP from the session's step results.
                    log("step ${result.step}: kept ${file.name} (${file.contentType}, ${file.size} bytes)")
                }
                for (track in result.tracks) {
                    log(
                        "step ${result.step}: ${track.name} (${track.kind.name.lowercase()}) " +
                            "${track.frames.size} frame(s) ${track.frames.joinToString { it.shape.contentToString() }}",
                    )
                }
            }
        }
    }

    /**
     * 10 · Streams — a run of audio with a start and an end. Experimental.
     *
     * A stream sends one input track a run of frames on the data channel, as fast as you have
     * them, with an explicit end: one reply of speech, say, that a talking-avatar model starts
     * rendering before the whole reply has arrived. The model reads every frame tagged with the
     * stream's id, then an end frame, so it never has to guess where a reply stops from silence.
     *
     * A stream needs no `publish()`. It needs reactor-runtime 3.13.0 or later, which takes streams
     * on every input track; on an older runtime `openStream()` throws. This sends two replies of a
     * tone, each written in 100 ms pieces as fast as the SDK takes them, into the track named by
     * `-PreactorStreamInputTrack` (`agent_audio` by default).
     */
    private suspend fun streamAudio(
        apiKey: String,
        log: Log,
        @Suppress("UNUSED_PARAMETER") sink: FrameSink?,
    ) {
        val model =
            streamModel ?: run {
                log("install with -PreactorStreamModel=owner/name: a model with an input audio track")
                return
            }
        val inputTrack = BuildConfig.REACTOR_STREAM_INPUT_TRACK.ifBlank { "agent_audio" }
        withReactor(model, apiKey, log) { reactor ->
            coroutineScope {
                // A refused stream arrives here as a StreamRefusedException naming it.
                val errors = launch { reactor.errors.collect { log("error: $it") } }
                reactor.status.first { it == ConnectionStatus.READY }

                val track = reactor.track(inputTrack)
                for (hz in listOf(440.0, 660.0)) {
                    track.openStream().use { reply ->
                        val pcm = tone(hz, seconds = 2.0)
                        val piece = STREAM_RATE / 10 * 2 // 100 ms of samples, in bytes
                        var start = 0
                        while (start < pcm.capacity()) {
                            val end = minOf(start + piece, pcm.capacity())
                            pcm.limit(end)
                            pcm.position(start)
                            reply.write(
                                pcm,
                                samplesPerChannel = (end - start) / 2,
                                sampleRate = STREAM_RATE,
                                channels = 1,
                            )
                            start = end
                        }
                        // Ended here, where a failure throws: close() at the end of use { } ends a
                        // stream too, but only best effort.
                        reply.end()
                        log("sent ${reply.id}: 2 s at ${hz.toInt()} Hz")
                    }
                }

                delay(5_000)
                errors.cancel()
            }
        }
    }

    private const val STREAM_RATE = 24_000

    /** Mono int16 PCM of a sine at [hz], little-endian in a direct buffer as a stream reads it. */
    private fun tone(
        hz: Double,
        seconds: Double,
    ): ByteBuffer {
        val count = (STREAM_RATE * seconds).toInt()
        val pcm = ByteBuffer.allocateDirect(count * 2).order(ByteOrder.LITTLE_ENDIAN)
        for (i in 0 until count) {
            pcm.putShort((8000 * sin(2 * PI * hz * i / STREAM_RATE)).toInt().toShort())
        }
        return pcm.flip() as ByteBuffer
    }

    private const val STEP_WIDTH = 320
    private const val STEP_HEIGHT = 180

    /** A solid BGRA frame whose colour follows [seq], in a direct buffer as pushFrame reads it. */
    private fun solidFrame(seq: Int): ByteBuffer {
        val pixels = ByteBuffer.allocateDirect(STEP_WIDTH * STEP_HEIGHT * 4)
        val pixel = byteArrayOf((seq * 7).toByte(), (seq * 13).toByte(), (seq * 29).toByte(), 255.toByte())
        while (pixels.hasRemaining()) pixels.put(pixel)
        return pixels.flip() as ByteBuffer
    }

    /**
     * A small gradient, encoded as PNG — Helios conditions on a decodable image, not raw pixels.
     *
     * In a direct buffer, because [Reactor.uploadBytes] reads it in place.
     */
    private fun gradientPng(
        width: Int,
        height: Int,
    ): ByteBuffer {
        val bitmap = Bitmap.createBitmap(width, height, Bitmap.Config.ARGB_8888)
        val png =
            try {
                for (y in 0 until height) {
                    for (x in 0 until width) {
                        bitmap.setPixel(x, y, Color.rgb(x * 255 / width, y * 255 / height, 128))
                    }
                }
                ByteArrayOutputStream().also { bitmap.compress(Bitmap.CompressFormat.PNG, 100, it) }.toByteArray()
            } finally {
                bitmap.recycle()
            }
        return ByteBuffer.allocateDirect(png.size).put(png).flip() as ByteBuffer
    }
}
