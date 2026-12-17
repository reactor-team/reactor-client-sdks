package inc.reactor.sdk;

import org.jspecify.annotations.Nullable;

/**
 * The runtime refused a stream on an input track and drops the rest of it: the track does not take
 * it, a fifth stream opened on the track, another client holds the track, or the stream's first
 * frames do not fit the track.
 *
 * <p>Code {@code stream_refused}: lowercase, as the runtime sends it. Experimental: may change in a
 * minor release.
 */
public final class StreamRefusedException extends ReactorException {

    private static final long serialVersionUID = 1L;

    StreamRefusedException(
            String message, @Nullable Integer status, @Nullable String operation, @Nullable Long retryAfterMs) {
        super(ErrorCode.STREAM_REFUSED.code(), message, status, operation, retryAfterMs);
    }
}
