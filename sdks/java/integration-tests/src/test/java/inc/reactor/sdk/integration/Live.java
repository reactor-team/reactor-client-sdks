package inc.reactor.sdk.integration;

import inc.reactor.sdk.ConflictException;
import inc.reactor.sdk.Reactor;
import inc.reactor.sdk.ReactorOptions;
import java.time.Duration;
import java.util.concurrent.CompletionException;
import java.util.concurrent.Semaphore;
import java.util.concurrent.TimeUnit;
import org.junit.jupiter.api.Assumptions;

/**
 * A real client, against a real model, over a real WebRTC connection.
 *
 * <p>Nothing here is faked. The unit suite proves the binding behaves against a library it can make
 * misbehave on purpose; this proves it behaves against the platform, which is the only place the
 * whole path exists — the coordinator, the codecs the fleet negotiates, the model contracts as
 * deployed rather than as declared.
 *
 * <p>{@code reactor/echo} because it declares all four combinations of kind and direction:
 * {@code webcam} and {@code mic} sendonly, {@code main_video} and {@code main_audio} recvonly. No
 * other published model exercises the send path at all.
 */
final class Live {

    static final String API_URL = System.getenv().getOrDefault("REACTOR_API_URL", "https://api.reactor.inc");
    static final String MODEL = firstSet("INTEGRATION_TESTS_REACTOR_MODEL", "REACTOR_MODEL_NAME", "reactor/echo");

    /**
     * Whether to talk to a local runtime, which takes no key: {@code REACTOR_LOCAL=true}, with
     * {@code REACTOR_API_URL} pointing at it. Only the suites that build their clients through
     * {@link #options()} honour it.
     */
    static final boolean LOCAL =
            "true".equalsIgnoreCase(System.getenv("REACTOR_LOCAL")) || "1".equals(System.getenv("REACTOR_LOCAL"));

    /**
     * A second local runtime, for a client a test opens beside its class's shared session: a local
     * runtime serves one session. Unset, those tests skip in local mode.
     */
    static final String SECOND_API_URL = System.getenv("REACTOR_SECOND_API_URL");

    /**
     * How long a local connect waits for the runtime to free up: well past the orphan timeout
     * scripts/local-runtime.sh starts it with.
     */
    private static final Duration LOCAL_BUSY_TIMEOUT = Duration.ofSeconds(30);

    private static String firstSet(String name, String fallback, String otherwise) {
        String value = System.getenv(name);
        if (value == null || value.isBlank()) {
            value = System.getenv(fallback);
        }
        return value == null || value.isBlank() ? otherwise : value;
    }

    /**
     * Options for {@link #MODEL}: local mode with no credentials when {@link #LOCAL}, the key
     * otherwise (or a skipped test without one).
     *
     * @return a builder the caller finishes
     */
    static ReactorOptions.Builder options() {
        ReactorOptions.Builder builder = ReactorOptions.builder(API_URL, MODEL);
        return LOCAL ? builder.local(true) : builder.apiKey(apiKey());
    }

    /**
     * Options for a client a test opens while its class's shared session is still open. Locally
     * that needs a runtime of its own, the second one; against a platform, a token as usual.
     *
     * @return a builder the caller finishes
     */
    static ReactorOptions.Builder ownClientOptions() {
        if (!LOCAL) {
            return ReactorOptions.builder(API_URL, MODEL).jwt(jwt());
        }
        Assumptions.assumeTrue(
                SECOND_API_URL != null && !SECOND_API_URL.isBlank(),
                "a local runtime serves one session; set REACTOR_SECOND_API_URL");
        return ReactorOptions.builder(SECOND_API_URL, MODEL).local(true);
    }

    /**
     * Connects {@code reactor}, and locally waits out a runtime that is still busy.
     *
     * <p>A local runtime serves one session and refuses a new one (409) while the previous one is
     * still closing, or orphaned by a client that went away without stopping it, until its orphan
     * timeout ends it. Against a platform this is a plain connect.
     *
     * @param reactor the client to connect
     */
    static void connect(Reactor reactor) {
        long deadline = System.nanoTime() + LOCAL_BUSY_TIMEOUT.toNanos();
        while (true) {
            try {
                reactor.connect().orTimeout(90, TimeUnit.SECONDS).join();
                return;
            } catch (CompletionException failed) {
                if (!LOCAL || !(failed.getCause() instanceof ConflictException) || System.nanoTime() > deadline) {
                    throw failed;
                }
            }
            try {
                Thread.sleep(500);
            } catch (InterruptedException interrupted) {
                Thread.currentThread().interrupt();
                throw new IllegalStateException("interrupted waiting for the local runtime", interrupted);
            }
        }
    }

    /** The tracks echo declares, named here so a test reads as what it is checking. */
    static final String VIDEO_IN = "webcam";

    static final String AUDIO_IN = "mic";
    static final String VIDEO_OUT = "main_video";
    static final String AUDIO_OUT = "main_audio";

    /**
     * Sessions this suite may be creating at once.
     *
     * <p>The model's session quota is shared with every other binding's suite and with anyone
     * running an example. Creating them one at a time costs a little wall clock and keeps this
     * suite from being the reason another one sees a 429.
     */
    private static final Semaphore CONNECTING = new Semaphore(1);

    /**
     * The shortest gap between two session creations, anywhere in this process.
     *
     * <p>Two quotas sit behind this and they are not the same thing: a rate limit on creating
     * sessions, and a ceiling on how many may exist at once. Pacing answers the first. The second
     * is why these tests share one client per class rather than opening one each — a suite that
     * needs a dozen sessions to check a dozen things will meet that ceiling on a busy afternoon
     * however politely it asks for them.
     */
    private static final Duration SESSION_INTERVAL = Duration.ofMillis(700);

    private static long lastCreatedAt;

    private Live() {}

    /**
     * A token, or a skipped test.
     *
     * <p>Locally, no key means these are skipped: a contributor should not need production
     * credentials to run the unit suite. In CI it fails instead — a required check that goes green
     * because a secret was missing is worse than one that fails.
     *
     * @return the token
     */
    static String jwt() {
        return Reactor.fetchJwt(API_URL, apiKey()).join();
    }

    /**
     * The key itself, for the tests that hand it to the client rather than minting first.
     *
     * @return the key
     */
    static String apiKey() {
        String key = System.getenv("INTEGRATION_TESTS_REACTOR_API_KEY");
        boolean inCi = "true".equals(System.getenv("CI"));
        if (key == null || key.isBlank()) {
            if (inCi) {
                throw new IllegalStateException(
                        "INTEGRATION_TESTS_REACTOR_API_KEY is not set. This suite gates CI and the"
                                + " release, and it cannot pass without reaching the platform — so a"
                                + " missing secret fails here rather than passing quietly.");
            }
            Assumptions.abort("INTEGRATION_TESTS_REACTOR_API_KEY is not set — skipping the live suite");
        }
        return key;
    }

    /**
     * Opens a client from {@link #options()}'s mode (a token, or local) and connects it.
     *
     * @return a connected client the caller closes
     */
    static Reactor connected() {
        return connected(
                LOCAL ? options() : ReactorOptions.builder(API_URL, MODEL).jwt(jwt()));
    }

    /**
     * Opens a client and connects it, one session at a time.
     *
     * @param options the client's options
     * @return a connected client the caller closes
     */
    static Reactor connected(ReactorOptions.Builder options) {
        try {
            if (!CONNECTING.tryAcquire(2, TimeUnit.MINUTES)) {
                throw new IllegalStateException("waited two minutes for a turn to create a session");
            }
        } catch (InterruptedException interrupted) {
            Thread.currentThread().interrupt();
            throw new IllegalStateException("interrupted waiting to create a session", interrupted);
        }
        pace();
        Reactor reactor = Reactor.open(options.build());
        try {
            connect(reactor);
            return reactor;
        } catch (RuntimeException failed) {
            reactor.close();
            throw failed;
        } finally {
            CONNECTING.release();
        }
    }

    /**
     * Waits for this process's turn to create a session.
     *
     * <p>Package-private for the one test that builds its own client rather than going through
     * {@link #connected}: the quota it paces against is per key, not per client.
     */
    static synchronized void pace() {
        long earliest = lastCreatedAt + SESSION_INTERVAL.toNanos();
        long wait = earliest - System.nanoTime();
        if (wait > 0) {
            try {
                Thread.sleep(Duration.ofNanos(wait));
            } catch (InterruptedException interrupted) {
                Thread.currentThread().interrupt();
            }
        }
        lastCreatedAt = System.nanoTime();
    }

    /**
     * Waits for something that a live session produces when it is ready to.
     *
     * @param what names the thing, for the failure message
     * @param timeout how long to wait
     * @param condition what to keep checking
     */
    static void await(String what, Duration timeout, java.util.function.BooleanSupplier condition) {
        long deadline = System.nanoTime() + timeout.toNanos();
        while (System.nanoTime() < deadline) {
            if (condition.getAsBoolean()) {
                return;
            }
            try {
                Thread.sleep(100);
            } catch (InterruptedException interrupted) {
                Thread.currentThread().interrupt();
                throw new IllegalStateException("interrupted waiting for " + what, interrupted);
            }
        }
        throw new AssertionError("waited " + timeout.toSeconds() + "s for " + what + " and it never happened");
    }
}
