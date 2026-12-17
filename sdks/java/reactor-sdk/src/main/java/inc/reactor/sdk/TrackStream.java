package inc.reactor.sdk;

import inc.reactor.sdk.internal.NativeStream;
import java.lang.ref.Cleaner;
import java.util.Locale;
import java.util.Objects;
import org.jspecify.annotations.Nullable;

/**
 * A stream on one input track: a run of frames with a start and an end, sent on the data channel as
 * fast as the caller has them. Obtain one from {@link Track#openStream()}.
 *
 * <pre>{@code
 * try (TrackStream reply = reactor.track("agent_audio").openStream()) {
 *     for (short[] chunk : speech) {           // int16 PCM, as it is generated
 *         reply.write(chunk, 24_000, 1);
 *     }
 *     reply.end();
 * }
 * }</pre>
 *
 * <p>The model reads every frame tagged with the stream's {@link #id()}, then an end frame, so it
 * can tell where a run stops without guessing from silence: one reply of speech, say, which a
 * talking-avatar model starts rendering before the whole reply has arrived. A stream's frames carry
 * no tag of their own.
 *
 * <p>Every call is synchronous. A {@code write} hands its frames to the data channel and returns,
 * or throws and sends nothing; nothing is buffered. The first write starts the stream, and an audio
 * stream's sample rate and channel count hold for every later write. {@link #end()} ends it; so
 * does its connection closing, after which every write throws {@link InvalidStateException}: after
 * a reconnect, open a new stream.
 *
 * <p>When the runtime refuses the stream (the track does not take it, a fifth stream opened on the
 * track, another client holds the track, or its first frames do not fit the track), the client's
 * error event reports a {@link StreamRefusedException} naming the stream's id, and every later write
 * and {@link #end()} throws one.
 *
 * <p><b>Close it.</b> {@link #close()} releases the stream, and ends it first, best effort, when it
 * sent frames and has not ended. A stream left to the garbage collector is closed the same way,
 * eventually; until then it holds one of the track's four stream slots. Call {@link #end()} before
 * closing to learn whether the end went out: {@code close()} never throws.
 *
 * <p>Thread-safe: calls from several threads are taken one at a time.
 *
 * <p>Experimental: may change in a minor release.
 */
public final class TrackStream implements AutoCloseable {

    private static final Cleaner CLEANER = Cleaner.create();

    private final NativeStream stream;
    private final String trackName;
    private final TrackKind kind;
    private final Cleaner.Cleanable cleanable;

    TrackStream(NativeStream stream, String trackName, TrackKind kind) {
        this.stream = stream;
        this.trackName = trackName;
        this.kind = kind;
        // The action is the native stream, which holds no reference back to this object.
        this.cleanable = CLEANER.register(this, stream);
    }

    /** @return the stream's id, as the model reads it in each frame's metadata and as a {@link
     *     StreamRefusedException} names it */
    public String id() {
        return stream.id();
    }

    /** @return the input track this stream feeds */
    public String trackName() {
        return trackName;
    }

    /**
     * Sends a piece of an audio stream: interleaved 16-bit PCM, at once.
     *
     * <p>From 8000 to 192000 Hz, with 1 to 8 channels. The runtime mixes it to mono and resamples
     * it to the track's rate. The first write sets the stream's rate and channels, and every later
     * write must match them. A piece larger than one data-channel message is sent as several.
     *
     * @param pcm the samples, across every channel; not empty
     * @param sampleRate samples per second
     * @param channels how many channels the samples are interleaved across
     * @throws InvalidStateException when the stream feeds a video track, the samples are not whole
     *     frames of {@code channels}, the format is out of range or differs from the first write's,
     *     there are no samples, the stream has ended, its connection closed, or it is closed
     * @throws StreamRefusedException when the runtime refused the stream
     * @throws DisconnectedException while the session is not ready
     */
    public void write(short[] pcm, int sampleRate, int channels) {
        Objects.requireNonNull(pcm, "pcm");
        requireKind(TrackKind.AUDIO);
        if (channels < 1) {
            throw Track.refusal("write", "channels must be positive; got " + channels + ".");
        }
        if (pcm.length % channels != 0) {
            throw Track.refusal(
                    "write",
                    "interleaved PCM must hold whole frames: " + pcm.length + " samples do not divide into " + channels
                            + " channels.");
        }
        stream.writeAudio(pcm, pcm.length / channels, sampleRate, channels, "write");
    }

    /**
     * Sends one BGRA picture of a video stream, at once, stamped now.
     *
     * <p>The model reads it as RGB with the stream's metadata. A picture is sent in one data-channel
     * message and cannot be split.
     *
     * @param bgra exactly {@code width * height * 4} bytes, in B, G, R, A order
     * @param width frame width in pixels
     * @param height frame height in pixels
     * @throws InvalidStateException when the stream feeds an audio track, the buffer is not the size
     *     the dimensions require, the stream has ended, its connection closed, or it is closed
     * @throws MessageTooLargeException when the picture is larger than one data-channel message
     * @throws StreamRefusedException when the runtime refused the stream
     * @throws DisconnectedException while the session is not ready
     */
    public void write(byte[] bgra, int width, int height) {
        write(bgra, PixelFormat.BGRA, width, height, null);
    }

    /**
     * Sends one BGRA picture of a video stream, at once, with an explicit capture time.
     *
     * @param bgra exactly {@code width * height * 4} bytes
     * @param width frame width in pixels
     * @param height frame height in pixels
     * @param captureTimeUs when this was captured, on the engine clock — see {@link
     *     Reactor#timeMicros()}. {@code null} means none
     * @throws ReactorException for any of the reasons {@link #write(byte[], int, int)} gives
     */
    public void write(byte[] bgra, int width, int height, @Nullable Long captureTimeUs) {
        write(bgra, PixelFormat.BGRA, width, height, captureTimeUs);
    }

    /**
     * Sends one picture laid out as {@code format}. {@link PixelFormat#RGB} is converted to BGRA,
     * opaque, before the write.
     *
     * @param pixels exactly {@code width * height * format.bytesPerPixel()} bytes
     * @param format how the pixels are laid out
     * @param width frame width in pixels
     * @param height frame height in pixels
     * @throws ReactorException for any of the reasons {@link #write(byte[], int, int)} gives
     */
    public void write(byte[] pixels, PixelFormat format, int width, int height) {
        write(pixels, format, width, height, null);
    }

    /**
     * Sends one picture laid out as {@code format}, with an explicit capture time.
     *
     * @param pixels exactly {@code width * height * format.bytesPerPixel()} bytes
     * @param format how the pixels are laid out
     * @param width frame width in pixels
     * @param height frame height in pixels
     * @param captureTimeUs when this was captured, on the engine clock, or {@code null} for none
     * @throws ReactorException for any of the reasons {@link #write(byte[], int, int)} gives
     */
    public void write(byte[] pixels, PixelFormat format, int width, int height, @Nullable Long captureTimeUs) {
        Objects.requireNonNull(pixels, "pixels");
        Objects.requireNonNull(format, "format");
        requireKind(TrackKind.VIDEO);
        Track.requireExactFrameSize("write", pixels, format, width, height);
        byte[] bgra = format == PixelFormat.RGB ? Track.rgbToBgra(pixels) : pixels;
        stream.writeVideo(bgra, width, height, captureTimeUs, "write");
    }

    /**
     * Ends the stream: the model reads its end frame after its last one.
     *
     * <p>A stream that sent nothing, or has ended, returns and sends nothing. On a failure the
     * stream stays open, so the end can be retried.
     *
     * @throws StreamRefusedException when the runtime refused the stream
     * @throws DisconnectedException while the session is not ready
     * @throws InvalidStateException when the stream is closed
     */
    public void end() {
        stream.end("end");
    }

    /**
     * Releases the stream, ending it first, best effort, when it sent frames and has not ended.
     * Every later call on it throws {@link InvalidStateException}. Closing a closed stream does
     * nothing, and this never throws a failure to end: call {@link #end()} first to learn of one.
     */
    @Override
    public void close() {
        cleanable.clean();
    }

    private void requireKind(TrackKind required) {
        if (kind != required) {
            String takes = kind == TrackKind.AUDIO ? "a short[] of PCM" : "a BGRA or RGB byte[]";
            String given = kind == TrackKind.AUDIO ? "a byte[] of pixels" : "a short[] of PCM";
            throw Track.refusal(
                    "write",
                    "stream \"" + id() + "\" feeds " + kind.name().toLowerCase(Locale.ROOT) + " track \"" + trackName
                            + "\", so write() takes " + takes + " rather than " + given + ".");
        }
    }

    @Override
    public String toString() {
        return "TrackStream[" + id() + " on " + trackName + (stream.isFreed() ? " closed" : " open") + "]";
    }
}
