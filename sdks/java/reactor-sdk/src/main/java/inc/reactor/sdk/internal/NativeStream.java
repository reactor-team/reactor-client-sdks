package inc.reactor.sdk.internal;

import inc.reactor.sdk.ErrorCode;
import inc.reactor.sdk.ReactorException;
import java.lang.foreign.Arena;
import java.lang.foreign.MemorySegment;
import java.lang.foreign.ValueLayout;
import org.jspecify.annotations.Nullable;

/**
 * One native stream, from {@code reactor_open_stream}, and the calls made on it.
 *
 * <p>Every call takes this object's monitor, and so does {@link #run()}: the header forbids freeing
 * a stream another call is using, and a {@code Cleaner} may run the free on its own thread while a
 * write that made the stream unreachable is still inside the library.
 *
 * <p>A stream needs no lease on the client's handle. It holds the native client weakly, so a write
 * after the client is closed is answered with an error rather than a use-after-free, and the
 * library it calls is the process-wide one, which closing a client does not unload.
 *
 * <p>Holds no reference to the public stream object: this is the cleaning action registered for
 * it, and an action that reached its own referent would keep it reachable forever.
 */
public final class NativeStream implements Runnable {

    private final Ffi ffi;
    private final String id;
    private final String trackName;

    /** The native stream, or {@code NULL} once freed. Guarded by {@code this}. */
    private MemorySegment stream;

    NativeStream(Ffi ffi, MemorySegment stream, String trackName) {
        this.ffi = ffi;
        this.stream = stream;
        this.trackName = trackName;
        String borrowed;
        try {
            borrowed = NativeStrings.borrow(
                    (MemorySegment) ffi.handle(Ffi.Symbol.INPUT_STREAM_ID).invokeExact(stream));
        } catch (Throwable t) {
            throw new IllegalStateException("reactor_input_stream_id could not be called", t);
        }
        // Copied now: the id is borrowed only until the free.
        this.id = borrowed == null ? "" : borrowed;
    }

    /** @return the stream's id, as the model reads it in each frame's metadata */
    public String id() {
        return id;
    }

    /** @return whether the stream has been freed */
    public synchronized boolean isFreed() {
        return stream.equals(MemorySegment.NULL);
    }

    /**
     * Sends interleaved PCM.
     *
     * @param pcm {@code samplesPerChannel * channels} samples
     * @param samplesPerChannel frames of audio in {@code pcm}
     * @param sampleRate samples per second
     * @param channels how many channels {@code pcm} interleaves
     * @param operation names the public call, for a refusal
     * @throws ReactorException the library's refusal, typed by its code, or one for a freed stream
     */
    public synchronized void writeAudio(
            short[] pcm, int samplesPerChannel, int sampleRate, int channels, String operation) {
        MemorySegment target = requireOpen(operation);
        MemorySegment returned;
        try (Arena call = Arena.ofConfined()) {
            MemorySegment samples = call.allocateFrom(ValueLayout.JAVA_SHORT, pcm);
            returned = (MemorySegment) ffi.handle(Ffi.Symbol.INPUT_STREAM_WRITE_AUDIO)
                    .invokeExact(target, samples, samplesPerChannel, sampleRate, channels);
        } catch (Throwable t) {
            throw new IllegalStateException("reactor_input_stream_write_audio could not be called", t);
        }
        throwIfError(returned, "write_audio");
    }

    /**
     * Sends one BGRA picture.
     *
     * @param bgra {@code width * height * 4} bytes
     * @param width in pixels
     * @param height in pixels
     * @param captureTimeUs when it was captured, or {@code null} for none
     * @param operation names the public call, for a refusal
     * @throws ReactorException the library's refusal, typed by its code, or one for a freed stream
     */
    public synchronized void writeVideo(
            byte[] bgra, int width, int height, @Nullable Long captureTimeUs, String operation) {
        MemorySegment target = requireOpen(operation);
        MemorySegment returned;
        try (Arena call = Arena.ofConfined()) {
            MemorySegment pixels = call.allocateFrom(ValueLayout.JAVA_BYTE, bgra);
            returned = (MemorySegment) ffi.handle(Ffi.Symbol.INPUT_STREAM_WRITE_VIDEO)
                    .invokeExact(
                            target,
                            pixels,
                            (long) bgra.length,
                            width,
                            height,
                            captureTimeUs == null ? 0 : 1,
                            captureTimeUs == null ? 0L : captureTimeUs.longValue());
        } catch (Throwable t) {
            throw new IllegalStateException("reactor_input_stream_write_video could not be called", t);
        }
        throwIfError(returned, "write_video");
    }

    /**
     * Ends the stream.
     *
     * @param operation names the public call, for a refusal
     * @throws ReactorException the library's refusal, typed by its code, or one for a freed stream
     */
    public synchronized void end(String operation) {
        MemorySegment target = requireOpen(operation);
        MemorySegment returned;
        try {
            returned = (MemorySegment) ffi.handle(Ffi.Symbol.INPUT_STREAM_END).invokeExact(target);
        } catch (Throwable t) {
            throw new IllegalStateException("reactor_input_stream_end could not be called", t);
        }
        throwIfError(returned, "end_stream");
    }

    /** Frees the stream, which ends it first, best effort, when it sent frames and has not ended. Once only. */
    @Override
    public synchronized void run() {
        MemorySegment target = stream;
        if (target.equals(MemorySegment.NULL)) {
            return;
        }
        stream = MemorySegment.NULL;
        try {
            ffi.handle(Ffi.Symbol.INPUT_STREAM_FREE).invokeExact(target);
        } catch (Throwable t) {
            throw new IllegalStateException("reactor_input_stream_free could not be called", t);
        }
    }

    private MemorySegment requireOpen(String operation) {
        if (stream.equals(MemorySegment.NULL)) {
            throw ReactorException.of(
                    ErrorCode.INVALID_STATE.code(),
                    operation + "() was called on stream \"" + id + "\" of track \"" + trackName
                            + "\", which is closed. Open a new one with Track.openStream().",
                    null,
                    operation,
                    null);
        }
        return stream;
    }

    private void throwIfError(MemorySegment returned, String operation) {
        String errorJson = NativeStrings.takeOwned(returned, ffi.handle(Ffi.Symbol.FREE_STRING));
        if (errorJson != null) {
            throw ErrorPayloads.parse(errorJson, operation);
        }
    }
}
