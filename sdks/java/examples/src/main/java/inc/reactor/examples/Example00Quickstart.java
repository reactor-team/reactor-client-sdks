package inc.reactor.examples;

// docs:start imports
import inc.reactor.sdk.*;
// docs:end imports

/**
 * 00 · Quickstart — the program the docs quickstart shows, kept here so CI builds it against the
 * SDK.
 *
 * <pre>
 * export REACTOR_API_KEY=rk_...
 * mise run example:java 00
 * </pre>
 *
 * <p>FastH3-Omni starts idle. After {@code connect()} reaches ready, this enables autoplay and
 * queues one eight-second clip, then prints the size of each decoded video frame as the clip
 * streams. The audio on {@code main_audio} is not received.
 *
 * @see <a href="https://docs.reactor.inc/quickstart">Quickstart</a>
 */
public final class Example00Quickstart {

    private Example00Quickstart() {}

    /**
     * Runs the example.
     *
     * @param args ignored
     * @throws Exception when the run fails
     */
    @SuppressWarnings("try") // `frames` is a resource for its close() only; the body never names it
    public static void main(String[] args) throws Exception {
        // docs:start quickstart
        String apiKey = System.getenv("REACTOR_API_KEY");
        if (apiKey == null) {
            System.err.println("set REACTOR_API_KEY");
            System.exit(1);
        }

        // The client exchanges the key for a token scoped to this model on connect.
        try (Reactor reactor = Reactor.open(ReactorOptions.builder("https://api.reactor.inc", "reactor/fast-h3-omni")
                .apiKey(apiKey)
                .build())) {
            try {
                reactor.connect().join();
                try (Subscription frames = reactor.track("main_video").onFrame((VideoFrame frame) -> {
                    System.out.printf("Frame: %dx%d%n", frame.width(), frame.height());
                })) {
                    reactor.sendCommand(
                                    "set_autoplay",
                                    JsonValue.object().put("enabled", true).build())
                            .join();
                    reactor.sendCommand(
                                    "enqueue",
                                    JsonValue.object()
                                            .put(
                                                    "prompt",
                                                    "A river winds through an alpine valley. The camera glides"
                                                            + " forward as water rushes and birds call.")
                                            .put("seconds", 8)
                                            .build())
                            .join();
                    System.out.println("Waiting for the clip. Press Enter to disconnect.");
                    System.in.read();
                }
            } finally {
                reactor.disconnect().join();
            }
        }
        // docs:end quickstart
    }
}
