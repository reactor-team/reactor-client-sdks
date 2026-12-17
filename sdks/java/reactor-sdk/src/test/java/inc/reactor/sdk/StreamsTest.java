package inc.reactor.sdk;

import static org.junit.jupiter.api.Assertions.assertArrayEquals;
import static org.junit.jupiter.api.Assertions.assertEquals;
import static org.junit.jupiter.api.Assertions.assertFalse;
import static org.junit.jupiter.api.Assertions.assertInstanceOf;
import static org.junit.jupiter.api.Assertions.assertThrows;
import static org.junit.jupiter.api.Assertions.assertTrue;

import inc.reactor.sdk.internal.FakeNativeLibrary;
import inc.reactor.sdk.internal.FakeNativeLibrary.StreamAudioWrite;
import inc.reactor.sdk.internal.FakeNativeLibrary.StreamVideoWrite;
import inc.reactor.sdk.internal.Ffi;
import java.util.List;
import org.junit.jupiter.api.DisplayName;
import org.junit.jupiter.api.Test;

/**
 * Streams: {@link Track#openStream()} and the {@link TrackStream} it opens, through the binding's
 * real downcalls against a fake library that records what crosses the boundary and answers errors
 * as owned strings, so the free path a real error takes runs here too.
 */
final class StreamsTest extends SendingFixture {

    private static final String REFUSED = "{\"code\":\"stream_refused\",\"message\":\"the runtime refused stream"
            + " 'stream-1' on track 'mic_in'\",\"recoverable\":false,\"track\":\"mic_in\",\"stream_id\":\"stream-1\"}";

    // ── Opening ─────────────────────────────────────────────────────────────

    @Test
    @DisplayName("an input track opens a stream without being published, and the stream reads its id")
    void anInputTrackOpensAStreamWithoutBeingPublished() {
        Track microphone = reactor.track("mic_in");
        assertFalse(microphone.isPublished());

        try (TrackStream stream = microphone.openStream()) {
            assertEquals("stream-1", stream.id());
            assertEquals("mic_in", stream.trackName());
            assertEquals(List.of("open:mic_in"), fake.streamCalls);
        }
    }

    @Test
    @DisplayName("a recvonly track is refused before the library is asked")
    void aRecvonlyTrackIsRefused() {
        Track output = reactor.track("screen_out");

        InvalidStateException thrown = assertThrows(InvalidStateException.class, output::openStream);
        assertTrue(thrown.getMessage().contains("recvonly"), thrown.getMessage());
        assertEquals("openStream", thrown.operation());
        assertTrue(fake.streamCalls.isEmpty());
    }

    @Test
    @DisplayName("a refusal from the core is thrown typed, and its error string is freed")
    void aRefusalFromTheCoreIsThrownTyped() {
        Track microphone = reactor.track("mic_in");
        fake.openStreamError =
                "{\"code\":\"INVALID_STATE\",\"message\":\"the runtime takes no streams on 'mic_in'\",\"recoverable\":false}";
        int freedBefore = fake.freeCallCount();

        InvalidStateException thrown = assertThrows(InvalidStateException.class, microphone::openStream);
        assertTrue(thrown.getMessage().contains("takes no streams"), thrown.getMessage());
        assertEquals(freedBefore + 1, fake.freeCallCount());
        assertTrue(fake.ownedStringsFreedExactlyOnce());
    }

    @Test
    @DisplayName("a library without streams still loads, and openStream says what to rebuild")
    void aLibraryWithoutStreamsSaysSo() {
        try (FakeNativeLibrary old = new FakeNativeLibrary()) {
            old.tracksJson = fake.tracksJson;
            old.removeSymbol("reactor_open_stream");
            try (Reactor client = Reactor.open(
                    ReactorOptions.builder("https://api.example.test", "owner/model")
                            .dispatcher(Runnable::run)
                            .build(),
                    arena -> Ffi.open(old.lookup()))) {
                client.connect();
                old.settleLastCall(true, "{}", null);

                InvalidStateException thrown =
                        assertThrows(InvalidStateException.class, client.track("mic_in")::openStream);
                assertTrue(thrown.getMessage().contains("predates streams"), thrown.getMessage());
                assertTrue(thrown.getMessage().contains("cargo build -p reactor-ffi --release"), thrown.getMessage());
            }
        }
    }

    // ── Writing ─────────────────────────────────────────────────────────────

    @Test
    @DisplayName("audio reaches the library with its samples, frame count, rate and channels")
    void audioReachesTheLibrary() {
        try (TrackStream stream = reactor.track("mic_in").openStream()) {
            stream.write(new short[] {1, -1, 2, -2}, 24_000, 2);
            stream.write(new short[] {3, 4}, 24_000, 1);
        }

        StreamAudioWrite stereo = assertInstanceOf(StreamAudioWrite.class, fake.streamCalls.get(1));
        assertEquals(fake.lastOpenedStream, stereo.stream());
        assertArrayEquals(new short[] {1, -1, 2, -2}, stereo.samples());
        assertEquals(2, stereo.samplesPerChannel());
        assertEquals(24_000, stereo.sampleRate());
        assertEquals(2, stereo.channels());
        StreamAudioWrite mono = assertInstanceOf(StreamAudioWrite.class, fake.streamCalls.get(2));
        assertArrayEquals(new short[] {3, 4}, mono.samples());
        assertEquals(2, mono.samplesPerChannel());
        assertEquals(1, mono.channels());
    }

    @Test
    @DisplayName("a rate or channel count the core range-checks is passed through, not refused here")
    void anOutOfRangeFormatReachesTheCore() {
        try (TrackStream stream = reactor.track("mic_in").openStream()) {
            stream.write(new short[8], 192_000, 8);
        }

        StreamAudioWrite write = assertInstanceOf(StreamAudioWrite.class, fake.streamCalls.get(1));
        assertEquals(192_000, write.sampleRate());
        assertEquals(8, write.channels());
        assertEquals(1, write.samplesPerChannel());
    }

    @Test
    @DisplayName("a picture reaches the library with its length, size and capture time; RGB goes as opaque BGRA")
    void aPictureReachesTheLibrary() {
        byte[] bgra = {1, 2, 3, 4, 5, 6, 7, 8};
        try (TrackStream stream = reactor.track("camera_in").openStream()) {
            stream.write(bgra, 2, 1, 42L);
            stream.write(new byte[] {9, 8, 7, (byte) 0xFF}, 1, 1);
            stream.write(new byte[] {1, 2, 3}, PixelFormat.RGB, 1, 1);
        }

        StreamVideoWrite stamped = assertInstanceOf(StreamVideoWrite.class, fake.streamCalls.get(1));
        assertArrayEquals(bgra, stamped.data());
        assertEquals(8, stamped.length());
        assertEquals(2, stamped.width());
        assertEquals(1, stamped.height());
        assertTrue(stamped.hasCaptureTime());
        assertEquals(42L, stamped.captureTimeUs());
        StreamVideoWrite unstamped = assertInstanceOf(StreamVideoWrite.class, fake.streamCalls.get(2));
        assertFalse(unstamped.hasCaptureTime(), "no capture time is sent as none, not as zero");
        StreamVideoWrite converted = assertInstanceOf(StreamVideoWrite.class, fake.streamCalls.get(3));
        assertArrayEquals(new byte[] {3, 2, 1, (byte) 0xFF}, converted.data());
    }

    @Test
    @DisplayName("a write of the wrong kind for the track is refused, naming the type it takes")
    void aWriteOfTheWrongKindIsRefused() {
        try (TrackStream audio = reactor.track("mic_in").openStream();
                TrackStream video = reactor.track("camera_in").openStream()) {
            InvalidStateException picture =
                    assertThrows(InvalidStateException.class, () -> audio.write(new byte[4], 1, 1));
            assertTrue(picture.getMessage().contains("takes a short[] of PCM"), picture.getMessage());
            InvalidStateException pcm =
                    assertThrows(InvalidStateException.class, () -> video.write(new short[2], 24_000, 1));
            assertTrue(pcm.getMessage().contains("takes a BGRA or RGB byte[]"), pcm.getMessage());
            assertEquals("write", pcm.operation());
        }

        assertEquals(List.of("open:mic_in", "open:camera_in", "free", "free"), fake.streamCalls);
    }

    @Test
    @DisplayName("a picture whose length is not width * height * 4 is refused, naming both numbers")
    void aPictureOfTheWrongSizeIsRefused() {
        try (TrackStream stream = reactor.track("camera_in").openStream()) {
            InvalidStateException thrown =
                    assertThrows(InvalidStateException.class, () -> stream.write(new byte[3], 2, 2));
            assertTrue(thrown.getMessage().contains("needs exactly 16 bytes; got 3"), thrown.getMessage());
        }

        assertEquals(List.of("open:camera_in", "free"), fake.streamCalls);
    }

    @Test
    @DisplayName("PCM that is not whole frames of its channels is refused before the library is asked")
    void pcmThatIsNotWholeFramesIsRefused() {
        try (TrackStream stream = reactor.track("mic_in").openStream()) {
            InvalidStateException thrown =
                    assertThrows(InvalidStateException.class, () -> stream.write(new short[3], 24_000, 2));
            assertTrue(thrown.getMessage().contains("whole frames"), thrown.getMessage());
            assertThrows(InvalidStateException.class, () -> stream.write(new short[2], 24_000, 0));
        }

        assertEquals(List.of("open:mic_in", "free"), fake.streamCalls);
    }

    @Test
    @DisplayName("a write the runtime refused throws StreamRefusedException, and its error string is freed")
    void aRefusedWriteThrowsStreamRefused() {
        try (TrackStream stream = reactor.track("mic_in").openStream()) {
            fake.streamWriteError = REFUSED;
            int freedBefore = fake.freeCallCount();

            StreamRefusedException thrown =
                    assertThrows(StreamRefusedException.class, () -> stream.write(new short[2], 24_000, 1));
            assertEquals("stream_refused", thrown.code());
            assertTrue(thrown.getMessage().contains("stream-1"), thrown.getMessage());
            assertEquals(freedBefore + 1, fake.freeCallCount());
            assertTrue(fake.ownedStringsFreedExactlyOnce());
        }
    }

    // ── Ending and closing ──────────────────────────────────────────────────

    @Test
    @DisplayName("end reaches the library; a failed end is thrown typed and leaves the stream open")
    void endReachesTheLibrary() {
        try (TrackStream stream = reactor.track("mic_in").openStream()) {
            fake.streamEndError = REFUSED;
            assertThrows(StreamRefusedException.class, stream::end);
            assertTrue(fake.ownedStringsFreedExactlyOnce());

            fake.streamEndError = null;
            stream.end();
        }

        assertEquals(List.of("open:mic_in", "end", "end", "free"), fake.streamCalls);
    }

    @Test
    @DisplayName("try-with-resources after end() frees the stream once, after its writes and its end")
    void tryWithResourcesFreesAfterTheEnd() {
        try (TrackStream stream = reactor.track("mic_in").openStream()) {
            stream.write(new short[2], 24_000, 1);
            stream.end();
        }

        assertEquals(4, fake.streamCalls.size());
        assertEquals("open:mic_in", fake.streamCalls.get(0));
        assertInstanceOf(StreamAudioWrite.class, fake.streamCalls.get(1));
        assertEquals(List.of("end", "free"), fake.streamCalls.subList(2, 4));
    }

    @Test
    @DisplayName("close frees the stream exactly once, and a closed stream refuses every later call")
    void closeFreesOnceAndLaterCallsAreRefused() {
        TrackStream stream = reactor.track("mic_in").openStream();
        stream.close();
        stream.close();

        assertEquals(List.of(fake.lastOpenedStream), fake.freedStreams);
        InvalidStateException write =
                assertThrows(InvalidStateException.class, () -> stream.write(new short[2], 24_000, 1));
        assertTrue(write.getMessage().contains("is closed"), write.getMessage());
        InvalidStateException end = assertThrows(InvalidStateException.class, stream::end);
        assertTrue(end.getMessage().contains("is closed"), end.getMessage());
        assertEquals("stream-1", stream.id(), "the id stays readable, copied before the free");
        assertTrue(stream.toString().contains("closed"), stream.toString());
        assertEquals(List.of("open:mic_in", "free"), fake.streamCalls);
    }
}
