package inc.reactor.sdk;

import org.jspecify.annotations.Nullable;

/**
 * The runtime refused a step — the request or the model turned it down. A request that fails the
 * runtime's check changes nothing. When the model's {@code process_input()} turns the step down,
 * the state keys and commands the step carried stay applied, and its frames stay buffered on the
 * model's input tracks, where the next step can read them. Don't resend them. {@link #entry()}
 * names the part of the request at fault ({@code "state.<key>"}, {@code "commands[<i>]"}, {@code
 * "media_input[<i>]"}), when one is.
 *
 * <p>Code {@code step_refused}: lowercase because it is the runtime's own code, passed through.
 */
public final class StepRefusedException extends ReactorException {

    private static final long serialVersionUID = 1L;

    StepRefusedException(
            String message, @Nullable Integer status, @Nullable String operation, @Nullable Long retryAfterMs) {
        super(ErrorCode.STEP_REFUSED.code(), message, status, operation, retryAfterMs);
    }
}
