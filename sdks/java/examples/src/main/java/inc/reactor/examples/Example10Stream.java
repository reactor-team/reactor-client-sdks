package inc.reactor.examples;

import inc.reactor.sdk.Reactor;
import inc.reactor.sdk.ReactorOptions;
import inc.reactor.sdk.Track;
import inc.reactor.sdk.TrackStream;
import java.util.Arrays;

/**
 * 10 · Streams — a run of audio with a start and an end. Experimental.
 *
 * <pre>
 * export REACTOR_API_KEY=rk_...
 * REACTOR_MODEL=owner/model mise run example:java 10
 * </pre>
 *
 * <p>A stream sends one input track a run of frames on the data channel, as fast as you have them,
 * with an explicit end: one reply of speech, say, that a talking-avatar model starts rendering
 * before the whole reply has arrived. The model reads every frame tagged with the stream's id, then
 * an end frame, so it never has to guess where a reply stops from silence.
 *
 * <p>A stream needs no {@code publish()}. It needs reactor-runtime 3.13.0 or later, which takes
 * streams on every input track; on an older runtime {@code openStream()} throws.
 *
 * <p>There is no default model: set {@code REACTOR_MODEL} to one with an input audio track, and
 * {@code REACTOR_INPUT_TRACK} to that track (default {@code agent_audio}). This sends two replies
 * of a tone, each written in 100 ms pieces as fast as the SDK takes them.
 */
public final class Example10Stream {

    private static final int RATE = 24_000;
    private static final int PIECE = RATE / 10; // 100 ms of samples

    private Example10Stream() {}

    /**
     * @param args ignored
     * @throws Exception when the run fails
     */
    public static void main(String[] args) throws Exception {
        String model = System.getenv("REACTOR_MODEL");
        if (model == null || model.isBlank()) {
            throw new IllegalStateException("set REACTOR_MODEL to a model with an input audio track, as owner/name");
        }
        String inputTrack = System.getenv().getOrDefault("REACTOR_INPUT_TRACK", "agent_audio");

        try (Reactor reactor = Reactor.open(ReactorOptions.builder(Examples.apiUrl(), model)
                .apiKey(Examples.apiKey())
                .build())) {
            // A refused stream arrives here as a StreamRefusedException naming it.
            reactor.onError(error -> System.out.println("error: " + error.getMessage()));

            reactor.connect().join();
            // Past connect() the session exists on the server: a failure below still
            // ends it, or it would linger until it expired.
            try {
                System.out.println("session: " + reactor.sessionId().orElse("?"));

                // docs:start stream-audio
                Track track = reactor.track(inputTrack);
                for (double hz : new double[] {440.0, 660.0}) {
                    try (TrackStream reply = track.openStream()) {
                        short[] pcm = tone(hz, 2.0);
                        for (int start = 0; start < pcm.length; start += PIECE) {
                            reply.write(Arrays.copyOfRange(pcm, start, Math.min(start + PIECE, pcm.length)), RATE, 1);
                        }
                        // The model reads the end frame after the last piece.
                        reply.end();
                        System.out.printf(java.util.Locale.ROOT, "sent %s: 2 s at %.0f Hz%n", reply.id(), hz);
                    }
                }
                // docs:end stream-audio

                Thread.sleep(5_000);
            } catch (RuntimeException | Error failure) {
                try {
                    reactor.disconnect().join();
                } catch (RuntimeException alsoFailed) {
                    failure.addSuppressed(alsoFailed);
                }
                throw failure;
            }
            reactor.disconnect().join();
        }
    }

    /** Mono 16-bit PCM of a sine at {@code hz}. */
    private static short[] tone(double hz, double seconds) {
        short[] samples = new short[(int) (RATE * seconds)];
        for (int i = 0; i < samples.length; i++) {
            samples[i] = (short) (8000 * Math.sin(2 * Math.PI * hz * i / RATE));
        }
        return samples;
    }
}
