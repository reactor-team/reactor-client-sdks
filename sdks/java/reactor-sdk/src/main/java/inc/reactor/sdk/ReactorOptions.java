package inc.reactor.sdk;

import java.util.LinkedHashMap;
import java.util.Map;
import java.util.Objects;
import org.jspecify.annotations.Nullable;

/**
 * What a client needs to be created.
 *
 * <p>There is no option for the audio device module, and that is the point. The FFI's plain
 * {@code reactor_create} takes its mode from an environment variable, and under the platform module
 * a model declaring a sendonly audio track is enough to put a live microphone on the wire. This SDK
 * always asks for the synthetic module, so nothing in the environment can open a device. Real
 * devices are an explicit, separate dependency.
 */
public final class ReactorOptions {

    private final String apiUrl;
    private final String modelName;
    private final @Nullable String jwt;
    private final @Nullable String apiKey;
    private final boolean local;
    private final boolean autoResumeTracks;
    private final Map<String, String> extraHeaders;
    private final @Nullable Dispatcher dispatcher;
    private final Generation generation;
    private final @Nullable Double stepTimeoutSeconds;
    private final @Nullable Long maxMessageSize;

    /** The lowest {@link Builder#maxMessageSize}: 256 KiB, what a data channel carries unchunked. */
    public static final long MIN_MAX_MESSAGE_SIZE = 256L * 1024;

    /** The highest {@link Builder#maxMessageSize}: 1 GiB. */
    public static final long MAX_MAX_MESSAGE_SIZE = 1024L * 1024 * 1024;

    private ReactorOptions(Builder builder) {
        this.apiUrl = builder.apiUrl;
        this.modelName = builder.modelName;
        this.jwt = builder.jwt;
        this.apiKey = builder.apiKey;
        this.local = builder.local;
        this.autoResumeTracks = builder.autoResumeTracks;
        this.extraHeaders = Map.copyOf(builder.extraHeaders);
        this.dispatcher = builder.dispatcher;
        this.generation = builder.generation;
        this.stepTimeoutSeconds = builder.stepTimeoutSeconds;
        this.maxMessageSize = builder.maxMessageSize;
    }

    /**
     * @param apiUrl the coordinator's base URL, e.g. {@code https://api.reactor.inc}
     * @param modelName the model, owner-qualified: {@code owner/name}. A bare name resolves under
     *     {@code reactor/}, which works by luck of ownership and answers 403 for anyone else's model
     * @return a builder
     */
    public static Builder builder(String apiUrl, String modelName) {
        return new Builder(apiUrl, modelName);
    }

    /** @return the coordinator's base URL */
    public String apiUrl() {
        return apiUrl;
    }

    /** @return the model to connect to */
    public String modelName() {
        return modelName;
    }

    /** @return the JWT, or {@code null} for an unauthenticated local-dev connection */
    public @Nullable String jwt() {
        return jwt;
    }

    /** @return the API key to exchange for a token at connect time, or {@code null} */
    public @Nullable String apiKey() {
        return apiKey;
    }

    /** @return whether to accept a local dev coordinator's self-signed certificate */
    public boolean local() {
        return local;
    }

    /** @return whether every recvonly track resumes automatically on connect and reconnect */
    public boolean autoResumeTracks() {
        return autoResumeTracks;
    }

    /** @return the extra headers sent on every coordinator and signaling request; never null */
    public Map<String, String> extraHeaders() {
        return extraHeaders;
    }

    /** @return where control events are delivered, or {@code null} for the client's own thread */
    public @Nullable Dispatcher dispatcher() {
        return dispatcher;
    }

    /** @return how the session generates: {@link Generation#STREAMED} unless asked otherwise */
    public Generation generation() {
        return generation;
    }

    /**
     * @return how many seconds a {@link Reactor#step step} may take, generation included, or
     *     {@code null} for the native library's default of 300
     */
    public @Nullable Double stepTimeoutSeconds() {
        return stepTimeoutSeconds;
    }

    /**
     * @return the largest data-channel message, in bytes, the client declares and accepts, or
     *     {@code null} for the native library's default of 256 MiB
     */
    public @Nullable Long maxMessageSize() {
        return maxMessageSize;
    }

    /** Builds {@link ReactorOptions}. */
    public static final class Builder {

        private final String apiUrl;
        private final String modelName;
        private @Nullable String jwt;
        private @Nullable String apiKey;
        private boolean local;
        private boolean autoResumeTracks = true;
        private Map<String, String> extraHeaders = Map.of();
        private @Nullable Dispatcher dispatcher;
        private Generation generation = Generation.STREAMED;
        private @Nullable Double stepTimeoutSeconds;
        private @Nullable Long maxMessageSize;

        private Builder(String apiUrl, String modelName) {
            this.apiUrl = Objects.requireNonNull(apiUrl, "apiUrl");
            this.modelName = Objects.requireNonNull(modelName, "modelName");
        }

        /**
         * @param jwt the token, from {@code Reactor.fetchJwt} or from your own backend
         * @return this builder
         */
        public Builder jwt(@Nullable String jwt) {
            this.jwt = jwt;
            return this;
        }

        /**
         * An API key the client exchanges for a token itself, on connect.
         *
         * <p>Use this or {@link #jwt}, not both — a token you supplied is yours, and wins. The
         * token this mints is scoped to {@code modelName}, so a leak is worth sessions on that
         * model rather than everything the key can reach. Adopting a session someone else created
         * needs a token bound to that session, and {@code connect(sessionId, ...)} mints one,
         * because a scoped token reaches only the sessions it created or was bound to.
         *
         * <p>A key belongs on a machine you control. Handing one to a client you do not is what
         * {@link Reactor#fetchJwt} and a backend of your own are for.
         *
         * @param apiKey the key, or {@code null}
         * @return this builder
         */
        public Builder apiKey(@Nullable String apiKey) {
            this.apiKey = apiKey;
            return this;
        }

        /**
         * @param local whether to accept a local dev coordinator's self-signed certificate
         * @return this builder
         */
        public Builder local(boolean local) {
            this.local = local;
            return this;
        }

        /**
         * @param autoResumeTracks whether every recvonly track resumes automatically on connect and
         *     reconnect. Defaults to {@code true}; pass {@code false} when the host wants to resume
         *     tracks itself instead.
         * @return this builder
         */
        public Builder autoResumeTracks(boolean autoResumeTracks) {
            this.autoResumeTracks = autoResumeTracks;
            return this;
        }

        /**
         * @param extraHeaders headers sent on every coordinator and signaling request. Defaults to
         *     none. The SDK's own headers are reserved, and a reserved name fails {@code connect}
         * @return this builder
         */
        public Builder extraHeaders(Map<String, String> extraHeaders) {
            this.extraHeaders = new LinkedHashMap<>(Objects.requireNonNull(extraHeaders, "extraHeaders"));
            return this;
        }

        /**
         * @param dispatcher where control events are delivered — {@code SwingUtilities::invokeLater},
         *     {@code Platform::runLater}, or your own. Defaults to a single thread the client owns
         * @return this builder
         */
        public Builder dispatcher(@Nullable Dispatcher dispatcher) {
            this.dispatcher = dispatcher;
            return this;
        }

        /**
         * How the session generates.
         *
         * <p>{@link Generation#STEPPED} asks for a session that generates one {@link Reactor#step
         * step} at a time instead of streaming. {@link Reactor#connect()} then fails with {@link
         * GenerationModeMismatchException} when the runtime does not start the session that way, as
         * one without stepped generation will not.
         *
         * @param generation the mode; defaults to {@link Generation#STREAMED}
         * @return this builder
         */
        public Builder generation(Generation generation) {
            this.generation = Objects.requireNonNull(generation, "generation");
            return this;
        }

        /**
         * How long a {@link Reactor#step step} may take, generation included, before it fails with
         * {@link RequestTimeoutException}. Stepped sessions only.
         *
         * @param seconds a finite, positive number of seconds; the native library's default is 300
         * @return this builder
         */
        public Builder stepTimeoutSeconds(double seconds) {
            this.stepTimeoutSeconds = seconds;
            return this;
        }

        /**
         * The largest data-channel message the client declares and accepts.
         *
         * <p>A connection carries the smaller of this and the runtime's own limit, which is 64 MiB
         * unless the model raises it, so a {@link Reactor#step step} whose result is larger than
         * either fails with {@link StepResultTooLargeException}.
         *
         * @param bytes from {@link ReactorOptions#MIN_MAX_MESSAGE_SIZE} (256 KiB) to {@link
         *     ReactorOptions#MAX_MAX_MESSAGE_SIZE} (1 GiB); the native library's default is 256 MiB
         * @return this builder
         */
        public Builder maxMessageSize(long bytes) {
            this.maxMessageSize = bytes;
            return this;
        }

        /**
         * @return the options
         * @throws IllegalArgumentException when a step timeout was set for a streamed session, or is
         *     not a finite, positive number — the first would be ignored in silence, and the second
         *     cannot become a duration — or when a message limit is outside 256 KiB to 1 GiB
         */
        public ReactorOptions build() {
            if (maxMessageSize != null
                    && (maxMessageSize < MIN_MAX_MESSAGE_SIZE || maxMessageSize > MAX_MAX_MESSAGE_SIZE)) {
                throw new IllegalArgumentException("maxMessageSize must be from " + MIN_MAX_MESSAGE_SIZE
                        + " (256 KiB) to " + MAX_MAX_MESSAGE_SIZE + " (1 GiB) bytes; got " + maxMessageSize);
            }
            if (stepTimeoutSeconds != null) {
                if (generation != Generation.STEPPED) {
                    throw new IllegalArgumentException(
                            "stepTimeoutSeconds only applies to a stepped session: set generation(Generation.STEPPED)"
                                    + " or drop the timeout");
                }
                if (!Double.isFinite(stepTimeoutSeconds) || stepTimeoutSeconds <= 0) {
                    throw new IllegalArgumentException(
                            "stepTimeoutSeconds must be a finite, positive number of seconds; got "
                                    + stepTimeoutSeconds);
                }
            }
            return new ReactorOptions(this);
        }
    }
}
