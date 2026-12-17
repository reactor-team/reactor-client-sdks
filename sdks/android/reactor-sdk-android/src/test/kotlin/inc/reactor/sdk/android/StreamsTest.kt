package inc.reactor.sdk.android

import inc.reactor.sdk.android.internal.TrackParsing
import org.junit.Assert.assertEquals
import org.junit.Assert.assertNull
import org.junit.Assert.assertThrows
import org.junit.Assert.assertTrue
import org.junit.Test
import java.nio.ByteBuffer
import java.util.concurrent.CountDownLatch
import java.util.concurrent.TimeUnit
import kotlin.concurrent.thread

/**
 * Streams: what `openStream()` and a [TrackStream] refuse before the native layer, what they pass
 * to it, and how its answers come back.
 */
class StreamsTest {
    /** One native stream, recording every call. */
    private class FakeStream(
        override val id: String,
    ) : StreamHandle {
        var answer: String? = null
        val audio = mutableListOf<List<Any>>()
        val video = mutableListOf<List<Any?>>()
        var lastPcm: ByteBuffer? = null
        var lastPixels: ByteBuffer? = null
        var ends = 0
        var frees = 0
        var block: (() -> Unit)? = null

        override fun writeAudio(
            pcm: ByteBuffer,
            samplesPerChannel: Int,
            sampleRate: Int,
            channels: Int,
        ): String? {
            block?.invoke()
            audio += listOf(samplesPerChannel, sampleRate, channels)
            lastPcm = pcm
            return answer
        }

        override fun writeVideo(
            pixels: ByteBuffer,
            width: Int,
            height: Int,
            captureTimeUs: Long?,
        ): String? {
            video += listOf(width, height, captureTimeUs)
            lastPixels = pixels
            return answer
        }

        override fun end(): String? {
            ends++
            return answer
        }

        override fun free() {
            frees++
        }
    }

    private val owner =
        object : TrackOwner {
            val opened = mutableListOf<String>()
            var refusal: String? = null
            var next = FakeStream("stream-1")

            override fun setVideoHandler(
                track: String,
                handler: (VideoFrame) -> Unit,
            ) = Unit

            override fun setAudioHandler(
                track: String,
                handler: (AudioFrame) -> Unit,
            ) = Unit

            override fun clearHandlers(track: String) = Unit

            override fun isPaused(track: String) = false

            // Never published: a stream must not need it.
            override fun publishState(track: String) = PublishState.UNPUBLISHED

            override suspend fun publish(track: String) = Unit

            override suspend fun unpublish(track: String) = Unit

            override suspend fun pause(track: String) = Unit

            override suspend fun resume(track: String) = Unit

            override fun pushVideoFrame(
                track: String,
                pixels: ByteBuffer,
                width: Int,
                height: Int,
                userData: ByteArray?,
            ) = Unit

            override fun pushAudioFrame(
                track: String,
                pcm: ByteBuffer,
                samplesPerChannel: Int,
                sampleRate: Int,
                channels: Int,
            ) = Unit

            override fun openStream(
                track: String,
                errorOut: Array<String?>,
            ): StreamHandle? {
                opened += track
                refusal?.let {
                    errorOut[0] = it
                    return null
                }
                return next
            }
        }

    private val declared =
        """
        [{"name":"agent_audio","kind":"audio","direction":"sendonly"},
         {"name":"reference","kind":"video","direction":"sendonly"},
         {"name":"main_video","kind":"video","direction":"recvonly"}]
        """.trimIndent()

    private fun track(name: String) = TrackParsing.parse(declared, owner).first { it.name == name }

    private fun audioStream(): Pair<TrackStream, FakeStream> {
        val native = owner.next
        return track("agent_audio").openStream() to native
    }

    private fun videoStream(): Pair<TrackStream, FakeStream> {
        val native = owner.next
        return track("reference").openStream() to native
    }

    private fun pcm(samples: Int): ByteBuffer = ByteBuffer.allocateDirect(samples * 2)

    private fun picture(
        width: Int,
        height: Int,
    ): ByteBuffer = ByteBuffer.allocateDirect(width * height * 4)

    // ── Opening ──────────────────────────────────────────────────────────────

    @Test
    fun `a stream opens on a sendonly track that was never published, and reads its id`() {
        val (stream, _) = audioStream()
        assertEquals("stream-1", stream.id)
        assertEquals("agent_audio", stream.trackName)
        assertEquals(listOf("agent_audio"), owner.opened)
    }

    @Test
    fun `a stream on a recvonly track is refused without reaching the native layer`() {
        val error =
            assertThrows(InvalidStateException::class.java) { track("main_video").openStream() }
        assertTrue(error.message!!.contains("recvonly"))
        assertEquals("openStream", error.operation)
        assertTrue("nothing must reach the native layer", owner.opened.isEmpty())
    }

    @Test
    fun `the core's refusal to open is thrown as its typed exception`() {
        owner.refusal =
            """{"code":"INVALID_STATE","message":"the runtime takes no streams on 'agent_audio'",""" +
            """"operation":"open_stream","recoverable":false}"""
        val error =
            assertThrows(InvalidStateException::class.java) { track("agent_audio").openStream() }
        assertEquals("INVALID_STATE", error.code)
        assertTrue(error.message!!.contains("takes no streams"))
        assertEquals("open_stream", error.operation)
    }

    // ── Writing ──────────────────────────────────────────────────────────────

    @Test
    fun `an audio write reaches the native layer as given, from the buffer's position`() {
        val (stream, native) = audioStream()
        val buffer = pcm(2400 + 1)
        buffer.putShort(0, 7)
        buffer.putShort(2, 0x1234)
        buffer.position(2)

        stream.write(buffer, samplesPerChannel = 2400, sampleRate = 24_000, channels = 1)

        assertEquals(listOf(listOf(2400, 24_000, 1)), native.audio)
        assertEquals(4800, native.lastPcm!!.remaining())
        assertEquals(
            "the native side reads from the slice's base, so it must start at the position",
            0x1234.toShort(),
            native.lastPcm!!.getShort(0),
        )
    }

    @Test
    fun `rates and channel counts are the core's to check, and its refusal is thrown typed`() {
        val (stream, native) = audioStream()
        // Outside what pushFrame takes, inside what a stream takes: it must reach the core.
        stream.write(pcm(960 * 6), samplesPerChannel = 960, sampleRate = 96_000, channels = 6)
        assertEquals(listOf(listOf(960, 96_000, 6)), native.audio)

        native.answer = """{"code":"INVALID_STATE","message":"sample rate 4000 Hz is out of range"}"""
        val error =
            assertThrows(InvalidStateException::class.java) {
                stream.write(pcm(160), samplesPerChannel = 160, sampleRate = 4000, channels = 1)
            }
        assertTrue(error.message!!.contains("out of range"))
    }

    @Test
    fun `a video write reaches the native layer, with and without a capture time`() {
        val (stream, native) = videoStream()
        stream.write(picture(4, 2), 4, 2)
        stream.write(picture(4, 2), 4, 2, captureTimeUs = 1_234_567L)

        assertEquals(listOf(listOf<Any?>(4, 2, null), listOf<Any?>(4, 2, 1_234_567L)), native.video)
        assertEquals(32, native.lastPixels!!.remaining())
    }

    @Test
    fun `a write of the wrong kind is refused, naming the kind the stream takes`() {
        val (audio, audioNative) = audioStream()
        val onAudio = assertThrows(InvalidStateException::class.java) { audio.write(picture(2, 2), 2, 2) }
        assertTrue(onAudio.message!!.contains("audio"))
        assertTrue("it names the write that fits: ${onAudio.message}", onAudio.message!!.contains("write(pcm"))
        assertTrue(audioNative.video.isEmpty())

        owner.next = FakeStream("stream-2")
        val (video, videoNative) = videoStream()
        val onVideo =
            assertThrows(InvalidStateException::class.java) {
                video.write(pcm(480), samplesPerChannel = 480, sampleRate = 48_000, channels = 1)
            }
        assertTrue(onVideo.message!!.contains("video"))
        assertTrue("it names the write that fits: ${onVideo.message}", onVideo.message!!.contains("write(pixels"))
        assertTrue(videoNative.audio.isEmpty())
    }

    @Test
    fun `audio buffers are checked as pushFrame checks them, before the native layer`() {
        val (stream, native) = audioStream()

        val short =
            assertThrows(BadRequestException::class.java) {
                stream.write(pcm(100), samplesPerChannel = 480, sampleRate = 48_000, channels = 1)
            }
        assertTrue("names what it got: ${short.message}", short.message!!.contains("200"))
        assertTrue("and what it needed: ${short.message}", short.message!!.contains("960"))

        assertThrows(BadRequestException::class.java) {
            stream.write(pcm(0), samplesPerChannel = 0, sampleRate = 48_000, channels = 1)
        }
        // -1 x -2 x 2 is 4 bytes: only the sign check stands between this and a huge unsigned read.
        assertThrows(BadRequestException::class.java) {
            stream.write(pcm(2), samplesPerChannel = -1, sampleRate = 48_000, channels = -2)
        }

        val heap =
            assertThrows(IllegalArgumentException::class.java) {
                stream.write(ByteBuffer.allocate(960), samplesPerChannel = 480, sampleRate = 48_000, channels = 1)
            }
        assertTrue(heap.message!!.contains("allocateDirect"))

        val odd = ByteBuffer.allocateDirect(961).apply { position(1) }
        assertThrows(BadRequestException::class.java) {
            stream.write(odd, samplesPerChannel = 480, sampleRate = 48_000, channels = 1)
        }

        assertTrue("nothing refused here reaches the native layer", native.audio.isEmpty())
    }

    @Test
    fun `pictures are checked as pushFrame checks them, before the native layer`() {
        val (stream, native) = videoStream()

        val short = assertThrows(BadRequestException::class.java) { stream.write(picture(2, 2), 4, 4) }
        assertTrue(short.message!!.contains("16") && short.message!!.contains("64"))
        assertThrows(BadRequestException::class.java) { stream.write(picture(1, 1), -1, -1) }
        assertThrows(IllegalArgumentException::class.java) { stream.write(ByteBuffer.allocate(16), 2, 2) }

        assertTrue(native.video.isEmpty())
    }

    @Test
    fun `a refused stream throws StreamRefusedException from every write and end`() {
        val (stream, native) = audioStream()
        native.answer =
            """{"code":"stream_refused","message":"a fifth stream on 'agent_audio'",""" +
            """"stream_id":"stream-1","recoverable":false}"""

        val write =
            assertThrows(StreamRefusedException::class.java) {
                stream.write(pcm(480), samplesPerChannel = 480, sampleRate = 48_000, channels = 1)
            }
        assertEquals("stream_refused", write.code)
        assertTrue(write.message!!.contains("fifth stream"))
        assertThrows(StreamRefusedException::class.java) { stream.end() }
    }

    // ── Ending and closing ───────────────────────────────────────────────────

    @Test
    fun `end reaches the native layer, and a failed end leaves the stream open`() {
        val (stream, native) = audioStream()
        stream.end()
        assertEquals(1, native.ends)

        native.answer = """{"code":"DISCONNECTED","message":"the session is not ready","recoverable":true}"""
        assertThrows(DisconnectedException::class.java) { stream.end() }

        native.answer = null
        stream.end()
        assertEquals(3, native.ends)
        assertEquals(0, native.frees)
    }

    @Test
    fun `close frees the native stream once, and every later call throws InvalidState`() {
        val (stream, native) = audioStream()
        stream.close()
        stream.close()
        assertEquals("a second close must not free twice", 1, native.frees)

        val write =
            assertThrows(InvalidStateException::class.java) {
                stream.write(pcm(480), samplesPerChannel = 480, sampleRate = 48_000, channels = 1)
            }
        assertTrue(write.message!!.contains("closed"))
        assertThrows(InvalidStateException::class.java) { stream.end() }
        assertTrue(native.audio.isEmpty())
        assertEquals(0, native.ends)
        assertTrue(stream.toString().contains("closed"))
    }

    @Test
    fun `use closes the stream`() {
        val (stream, native) = audioStream()
        stream.use { it.end() }
        assertEquals(1, native.frees)
    }

    /** A free while a write is still reading the stream is a use-after-free in the native layer. */
    @Test
    fun `close waits for a write in progress`() {
        val (stream, native) = audioStream()
        val writing = CountDownLatch(1)
        val release = CountDownLatch(1)
        native.block = {
            writing.countDown()
            release.await(5, TimeUnit.SECONDS)
        }

        var failure: Throwable? = null
        val writer =
            thread {
                failure = runCatching { stream.write(pcm(480), 480, 48_000, 1) }.exceptionOrNull()
            }
        assertTrue(writing.await(5, TimeUnit.SECONDS))
        val closer = thread { stream.close() }
        closer.join(200)
        assertEquals("close must not free while the write is in the native layer", 0, native.frees)

        release.countDown()
        writer.join(5_000)
        closer.join(5_000)
        assertNull(failure)
        assertEquals(1, native.frees)
    }
}
