package inc.reactor.sdk.kotlin

import inc.reactor.sdk.InvalidStateException
import inc.reactor.sdk.internal.FakeNativeLibrary.StreamAudioWrite
import org.junit.jupiter.api.Assertions.assertEquals
import org.junit.jupiter.api.Assertions.assertInstanceOf
import org.junit.jupiter.api.Assertions.assertTrue
import org.junit.jupiter.api.Test
import org.junit.jupiter.api.assertThrows

/** Streams through the Kotlin surface, which hands back the binding's own stream. */
class StreamsTest : FacadeFixture() {

    @Test
    fun `use writes, ends and closes the stream the binding opened`() {
        client.track("mic_in").openStream().use { reply ->
            assertEquals("stream-1", reply.id())
            reply.write(shortArrayOf(1, 2), 24_000, 1)
            reply.end()
        }

        assertEquals("open:mic_in", fake.streamCalls[0])
        assertInstanceOf(StreamAudioWrite::class.java, fake.streamCalls[1])
        assertEquals(listOf("end", "free"), fake.streamCalls.subList(2, 4))
    }

    @Test
    fun `a recvonly track is refused by the binding's own check`() {
        val raised = assertThrows<InvalidStateException> { client.track("screen_out").openStream() }
        assertTrue(raised.message!!.contains("recvonly"), raised.message)
        assertTrue(fake.streamCalls.isEmpty())
    }
}
