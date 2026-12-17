/* reactor_ffi.h — C API for the Reactor SDK core
 *
 * Build the shared library:
 *   cargo build -p reactor-ffi --release
 *
 * macOS : target/release/libreactor_ffi.dylib
 * Linux : target/release/libreactor_ffi.so
 * Windows: target/release/reactor_ffi.dll
 *
 * Thread safety
 * ─────────────
 * No callback runs on the caller's thread, and callbacks may run concurrently.
 * Strings and buffers handed to a callback are valid only for its duration —
 * copy anything you need to keep.
 *
 * Callbacks are delivered on threads dedicated to them, so a callback that
 * blocks — taking the CPython GIL, attaching to the JVM — is tolerated and
 * delays only its own stream.  It never stalls WebRTC decoding or the internal
 * tokio runtime.  There are three such threads, because their backpressure
 * differs:
 *
 *   - Control events (on_status, on_error, on_message, on_runtime_message,
 *     on_track, on_capabilities, on_session_id) and the completion callbacks
 *     (reactor_completion_fn and reactor_step_completion_fn, invoked exactly
 *     once per call) share one thread,
 *     with an unbounded queue: they are low-rate, and losing one would leave you
 *     with a wrong view of the session.
 *   - on_frame has its own thread and a one-deep queue.  If you are slower than
 *     the incoming frame rate you get the newest frame and the ones in between
 *     are dropped, because a stale frame costs latency without buying anything.
 *   - on_audio has its own thread and a short queue that keeps its backlog and
 *     refuses new arrivals when full, since there the queue is the jitter buffer
 *     and a hole in it is audible.
 *
 * Blocking is therefore safe, but still not free: whatever you block, you drop.
 *
 * The caller is responsible for ensuring that `userdata` pointers are safe
 * to dereference from any thread that may call the callbacks.
 *
 * Teardown
 * ────────
 * reactor_destroy() blocks until every callback in flight has returned, and no
 * callback starts after it.  It is therefore the boundary to release your
 * callback context on — a ctypes trampoline, a cgo.Handle, a JNI GlobalRef —
 * and doing so any earlier is a use-after-free.
 *
 * Check the return value.  0 means quiescence was reached and releasing is safe;
 * -1 means a callback is still running and the pointers must be kept alive
 * instead, which happens if the host is wedged (a callback waiting on a GIL an
 * already-finalising interpreter will never release) or if destroy was called
 * from inside one of the handle's own callbacks.  Tearing down while your
 * runtime is still running keeps you on the 0 path.
 */

#ifndef REACTOR_FFI_H
#define REACTOR_FFI_H

#ifdef __cplusplus
extern "C" {
#endif

#include <stddef.h>
#include <stdint.h>

/* ── ABI version ──────────────────────────────────────────────────────────── */

/*
 * The version of this ABI, as a monotonic integer.
 *
 * Two halves of one check.  REACTOR_ABI_VERSION is what the header you are
 * compiling against says; reactor_abi_version() is what the library you end up
 * loading says.  Compare them at startup and refuse to run when they differ,
 * naming both numbers — nothing else catches this failure.
 * scripts/check-abi-parity.py compares the hand-written copies of this ABI *by
 * function name only* — arity and types are not checked and cannot be — so a
 * function that gained a parameter still links, still resolves, and corrupts the
 * stack at the call.  It does not fail at load.  It looks like a hang, or like
 * the operation silently doing nothing.  Twice now the library on disk was simply
 * older than the crates.
 *
 * A macro rather than only prose so a binding can make that comparison without
 * hard-coding a number of its own, which would be a third copy of it.
 *
 * Bump it when an existing declaration below changes: a parameter added or
 * removed, a type changed, a return value repurposed.  Do NOT bump it when a
 * function is added — a binding built against the older version calls everything
 * it knows about exactly as before, and refusing to run would strand it for no
 * reason.
 */
#define REACTOR_ABI_VERSION 5

uint32_t reactor_abi_version(void);

/* ── Opaque client handle ─────────────────────────────────────────────────── */

typedef struct ReactorHandle ReactorHandle;

/* ── Event callback types ─────────────────────────────────────────────────── */

/* Status string: "disconnected" | "connecting" | "waiting" | "ready" */
typedef void (*reactor_on_status_fn)(const char *status, void *userdata);

/* JSON object: { code, message, recoverable, timestamp_ms, status?, operation? }
 * — the same shape and the same codes as reactor_completion_fn's error_json,
 * documented there. */
typedef void (*reactor_on_error_fn)(const char *error_json, void *userdata);

/* JSON object: model application message */
typedef void (*reactor_on_message_fn)(const char *msg_json, void *userdata);

/* JSON object: runtime (platform) message */
typedef void (*reactor_on_runtime_message_fn)(const char *msg_json, void *userdata);

/* Incoming media track.  mid_or_null may be NULL if unresolved. */
typedef void (*reactor_on_track_fn)(const char *name, const char *mid_or_null, void *userdata);

/* JSON object: { protocol_version, tracks:[{name,kind,direction}], commands:[…] } */
typedef void (*reactor_on_capabilities_fn)(const char *caps_json, void *userdata);

/* session_id_or_null is NULL when the session is cleared. */
typedef void (*reactor_on_session_id_fn)(const char *session_id_or_null, void *userdata);

/*
 * Raw video frame in BGRA format (B, G, R, A bytes).  width * height * 4 bytes.
 *
 * track_name names the declared track the frame arrived on — every recvonly video
 * track decodes into this one callback, so it is the only thing that tells them
 * apart.  Empty ("") when the transceiver could not be matched to a declared
 * track; never NULL.
 *
 * Call reactor_frame_delivered() from inside the callback right before the
 * app's handler runs: the frame's "delivery" stage in client stats ends there,
 * covering the binding's own copying and routing.  A frame the callback drops
 * without calling it is not counted.
 */
typedef void (*reactor_on_frame_fn)(
    const char *track_name,
    const uint8_t *data, uint32_t width, uint32_t height,
    uint64_t frame_id,       /* 0 when no metadata trailer present */
    /* When the sender says it captured the frame, in µs on the sender's own
     * clock — its declared capture time, or a reading its transport took for it.
     * Differences between stamps from one sender are what it supports; it is not
     * comparable with a local clock.  0 when no metadata. */
    uint64_t timestamp_us,
    const uint8_t *user_data, uint32_t user_data_len, /* NULL/0 when no metadata */
    void *userdata
);

/*
 * Audio frame callback: the track the frame arrived on (as reactor_on_frame_fn),
 * interleaved int16 PCM, total sample count, sample rate (Hz), channels.
 */
typedef void (*reactor_on_audio_fn)(const char *track_name, const int16_t *samples, uint32_t num_samples, uint32_t sample_rate, uint32_t channels, void *userdata);

/* ── Callbacks registration struct ───────────────────────────────────────── */

typedef struct ReactorCallbacks {
    reactor_on_status_fn          on_status;           /* nullable */
    reactor_on_error_fn           on_error;            /* nullable */
    reactor_on_message_fn         on_message;          /* nullable */
    reactor_on_runtime_message_fn on_runtime_message;  /* nullable */
    reactor_on_track_fn           on_track;            /* nullable */
    reactor_on_capabilities_fn    on_capabilities;     /* nullable */
    reactor_on_session_id_fn      on_session_id;       /* nullable */
    reactor_on_frame_fn           on_frame;            /* nullable; own thread, newest frame wins if you fall behind */
    reactor_on_audio_fn           on_audio;            /* nullable; own thread, ~10 ms/frame, short queue */
    void                         *userdata;             /* passed through to every callback */
} ReactorCallbacks;

/* ── Async completion callback ────────────────────────────────────────────── */

/*
 * Called exactly once when an async operation completes.
 *   ok         : 1 on success, 0 on error
 *   result_json: JSON result string on success (NULL if the operation is void)
 *   error_json : JSON error object on failure (NULL on success)
 * Both strings are freed after the callback returns; copy them if needed.
 *
 * The third argument used to be a bare human-readable string, and callers that
 * only printed it now print JSON.  It carries what that string could not:
 *
 *   {
 *     "code":        stable, matchable — see below; never empty
 *     "message":     human-readable, the old string
 *     "recoverable": bool — whether the same call could pass later
 *     "status":      HTTP status, present only when the failure came from one
 *     "operation":   which call failed, e.g. "connect", "send_command"
 *     "entry":       for step_refused and step_command_failed, the part of the
 *                    step request at fault ("state.<key>", "commands[<i>]",
 *                    "media_input[<i>]"), present only when one is
 *     "command_code": for step_command_failed, the code the failing handler
 *                    raised (its CommandError code, or internal_error)
 *     "track":       the track a runtime error event names, present only when
 *                    it names one: for input_decode_failed, the input track
 *                    whose next pushed frame must be a keyframe
 *     "stream_id":   the stream a runtime error event names, present only when
 *                    it names one: for stream_refused, the refused stream.
 *                    Experimental: may change in a minor release.
 *   }
 *
 * "code" is one of INVALID_STATE, DISCONNECTED, NETWORK_ERROR, REQUEST_TIMEOUT,
 * TRANSPORT_ERROR, UNAUTHORIZED, NOT_FOUND, CONFLICT, RATE_LIMITED, BAD_REQUEST,
 * SERVER_ERROR, VERSION_MISMATCH, DECODE_FAILED, SESSION_TERMINAL,
 * MESSAGE_TOO_LARGE, ABORTED, GENERATION_MODE_MISMATCH,
 * DATA_CHANNEL_CHUNKING_REQUIRED, UNSUPPORTED_FRAME_ENCODING, INTERNAL_ERROR,
 * step_refused, step_not_ready, step_result_too_large, step_command_failed,
 * step_session_ended, stream_refused — *or* a code the platform sent for a
 * rejected control request, command, recording or step, which is open-ended.
 * (The first five lowercase ones name the outcomes the runtime reports for a
 * step, see reactor_step; stream_refused is the runtime refusing a stream.)
 * Treat
 * an unrecognised code as an error you cannot classify, never as a parse failure.
 *
 * on_error reports the same codes, in the same shape plus "timestamp_ms".  The
 * two channels used to disagree — a 401 during connect was UNAUTHORIZED and not
 * recoverable to the caller, and CONNECTION_FAILED and recoverable on the event.
 * There is no "component" field: which tier of the platform failed is not
 * something a caller can act on, and splitting the codes by it is what produced
 * two names for one failure.
 */
typedef void (*reactor_completion_fn)(
    int         ok,
    const char *result_json,
    const char *error_json,
    void       *userdata
);

/* ── Authentication ───────────────────────────────────────────────────────── */

/*
 * Exchange an API key for a JWT.
 *
 * Takes no handle: everything below wants a token, and a caller holding a key
 * needs this first.  It is one POST, and it lives here so a binding in a language
 * with no HTTP client in its standard library does not have to take on a TLS
 * stack to make it.
 *
 *   api_url      — coordinator base URL, e.g. "https://api.reactor.inc"
 *   api_key      — the key to exchange
 *   options_json — nullable.  JSON object:
 *                    {
 *                      "models":                        ["owner/name", …],  // scopes the token
 *                      "sessions":                      ["id", …],          // binds it to existing sessions
 *                      "max_sessions":                  n,   // scoped tokens only
 *                      "max_session_duration_seconds":  n,   // scoped tokens only; 1-86400
 *                      "expires_after":                 seconds             // server clamps it
 *                    }
 *                  Null (or "{}") mints a token carrying everything the key's
 *                  roles allow — fine server-to-server, wrong to hand to a client
 *                  you do not control.  An **unrecognised key in this object is
 *                  an error**: dropping a misspelt "models" in silence would mint
 *                  exactly the unscoped token the caller was avoiding.
 *   local        — non-zero to accept a dev coordinator's self-signed certificate
 *   completion   — result_json is {"jwt": "…"} on success; on failure the usual
 *                  error object, so a rejected key reports UNAUTHORIZED and an
 *                  unreachable coordinator NETWORK_ERROR.
 *
 * There is no handle, so reactor_destroy() is not the boundary for the callback
 * context here: the completion fires exactly once, and the context must stay
 * valid until it does.  Release it from inside the completion, or after.
 *
 * For the same reason a null api_url or api_key *completes with an error*, where
 * the handle-taking calls below return without completing at all.  There, a null
 * handle is something the binding already had to check; here there is no handle to
 * have checked, so the only alternative would be a future nothing ever resolves.
 */
void reactor_fetch_jwt(
    const char           *api_url,
    const char           *api_key,
    const char           *options_json,  /* nullable */
    int                   local,
    reactor_completion_fn completion,
    void                 *userdata
);

/* ── Lifecycle ────────────────────────────────────────────────────────────── */

/*
 * Create a new Reactor client.
 *
 *   api_url            — coordinator base URL, e.g. "https://api.reactor.inc"
 *   model_name         — model to connect to
 *   jwt                — JWT token, or NULL for unauthenticated (local dev)
 *   local              — non-zero to enable local-dev mode (skips TLS cert checks, etc.)
 *   auto_resume_tracks — non-zero resumes every recvonly track on connect and
 *                        reconnect; zero leaves recvonly tracks paused until the
 *                        host resumes them itself. Pass non-zero unless the
 *                        caller explicitly opted out.
 *   callbacks          — event callbacks struct, or NULL (no events)
 *   sdk_version        — reported as client_info.sdk_version to the coordinator, or NULL
 *                        to fall back to reactor-core's own workspace version. Pass your
 *                        binding's published package version (npm/PyPI/etc.), not this
 *                        default — the coordinator needs to see what actually shipped.
 *   sdk_type           — reported as client_info.sdk_type, or NULL to fall back to
 *                        "ffi". Pass a language tag ("python", "cpp", …) so the
 *                        coordinator can tell bindings apart; every FFI binding
 *                        defaults to the same "ffi" otherwise.
 *
 * Returns NULL only on allocation failure (extremely unlikely).
 * The returned handle must be destroyed with reactor_destroy().
 */
ReactorHandle *reactor_create(
    const char           *api_url,
    const char           *model_name,
    const char           *jwt,        /* nullable */
    int                   local,
    int                   auto_resume_tracks,
    const ReactorCallbacks *callbacks, /* nullable */
    const char           *sdk_version, /* nullable */
    const char           *sdk_type     /* nullable */
);

/*
 * Like reactor_create but selects the audio device module explicitly:
 *   adm_mode 0 = synthetic (no audio hardware: the app pushes PCM with
 *                            reactor_push_audio_frame and receives decoded audio
 *                            through on_audio),
 *            1 = platform  (real mic capture + speaker playout, with AEC/NS/AGC),
 *            other        = the default, which is synthetic.
 *
 * Synthetic is the default deliberately: nothing opens the microphone unless you
 * ask for it with 1.  A model declaring a sendonly audio track is not you asking —
 * under the platform module that alone put live microphone audio on the wire.
 *
 * sdk_version and sdk_type: see reactor_create.
 */
ReactorHandle *reactor_create_with_adm(
    const char           *api_url,
    const char           *model_name,
    const char           *jwt,        /* nullable */
    int                   local,
    int                   auto_resume_tracks,
    const ReactorCallbacks *callbacks, /* nullable */
    int                   adm_mode,
    const char           *sdk_version, /* nullable */
    const char           *sdk_type     /* nullable */
);

/*
 * Create a client from a JSON object of options — the creation call to use for
 * stepped generation, and the one new creation-time options will be added to,
 * since a key is not a signature change.
 *
 *   api_url, model_name, jwt, callbacks — as reactor_create.
 *   options_json     — nullable (every default).  JSON object, every key optional:
 *                        {
 *                          "local":                bool,   // default false
 *                          "auto_resume_tracks":   bool,   // default true
 *                          "adm":                  "synthetic" | "platform",
 *                                                          // default as reactor_create:
 *                                                          // synthetic, unless the
 *                                                          // REACTOR_WEBRTC_ADM env var
 *                                                          // says "platform"
 *                          "sdk_version":          "…",    // as reactor_create
 *                          "sdk_type":             "…",    // as reactor_create
 *                          "generation":           "streamed" | "stepped",
 *                                                          // default "streamed"
 *                          "step_timeout_seconds": n,      // > 0; default 300;
 *                                                          // too long = no limit
 *                          "max_message_size":     n       // bytes, 262144 to
 *                                                          // 1073741824; default
 *                                                          // 268435456 (256 MiB)
 *                        }
 *                      max_message_size is the largest data-channel message the
 *                      client declares and accepts. A connection carries the
 *                      smaller of it and the runtime's limit (64 MiB unless the
 *                      model raises it), so a step result larger than either
 *                      fails with step_result_too_large.
 *                      An **unrecognised key, or a value of the wrong type, is
 *                      an error**: a misspelt "generation" would otherwise create
 *                      a streamed client for a caller about to wait on steps.
 *   error_out        — nullable.  When the options are refused this returns NULL
 *                      and, if error_out is not NULL, stores there a heap JSON
 *                      error object (code INVALID_STATE, operation "create") to
 *                      free with reactor_free_string().  Untouched on success.
 *
 * "generation": "stepped" asks the runtime for a stepped session.
 * reactor_connect() then fails with GENERATION_MODE_MISMATCH when the runtime
 * does not report starting in that mode — a runtime without stepped generation
 * ignores the request, and the client would otherwise wait on steps from a
 * streaming session.  A streamed request accepts a runtime that reports nothing.
 * A stepped session also needs data-channel chunking: reactor_connect() fails
 * with DATA_CHANNEL_CHUNKING_REQUIRED when this library or the runtime did not
 * negotiate it, since without it a single camera frame outgrows a message.
 *
 * The returned handle must be destroyed with reactor_destroy().
 */
ReactorHandle *reactor_create_with_options(
    const char             *api_url,
    const char             *model_name,
    const char             *jwt,          /* nullable */
    const ReactorCallbacks *callbacks,    /* nullable */
    const char             *options_json, /* nullable */
    char                  **error_out     /* nullable */
);

/*
 * Destroy a handle, and with it the right to call back into the host.
 *
 * Returns 0 when no callback is running and none will start.  That is the only
 * answer on which you may release whatever your callback pointers refer to — a
 * ctypes trampoline, a cgo.Handle, a JNI GlobalRef.
 *
 * Returns -1 when a callback is still executing and could not be waited for.
 * The handle is released either way, but the callback pointers must be kept
 * alive; leaking them is correct, freeing them is a use-after-free.  Two ways to
 * get here: the host is wedged (a callback blocked on a lock this library cannot
 * make it give up, such as a GIL an already-finalising interpreter will never
 * release), or this was called from inside one of the handle's own callbacks,
 * which is therefore still on the stack.
 *
 * NULL is accepted and returns 0.
 *
 * Callers that previously treated this as returning void keep working; the extra
 * return value is ignored by the caller's calling convention.
 */
int reactor_destroy(ReactorHandle *handle);

/* ── Async operations ─────────────────────────────────────────────────────── */

/*
 * Connect: create (or adopt) a session and establish the WebRTC transport.
 *   session_id    — nullable; pass NULL to create a new session.
 *   connection_id — nullable; pass NULL to register a new connection. Non-NULL
 *                   adopts a connection id a backend already registered for
 *                   this session, the same way a non-NULL session_id adopts an
 *                   existing session — most callers pass NULL for both.
 *   completion    — called with ok=1 and result_json="{}" on success.
 */
void reactor_connect(
    ReactorHandle       *handle,
    const char          *session_id,     /* nullable */
    const uint32_t      *connection_id,  /* nullable */
    reactor_completion_fn completion,
    void                *userdata
);

/*
 * Disconnect and end the session server-side.  Not recoverable -- call
 * reactor_reconnect instead of reactor_disconnect + reactor_connect to keep it.
 */
void reactor_disconnect(
    ReactorHandle       *handle,
    reactor_completion_fn completion,
    void                *userdata
);

/*
 * Reconnect using the existing session -- after a transient failure, or from
 * "ready" to deliberately cycle the connection.  Tears down the live connection
 * first if there is one, without ending the session server-side.  Fails if there
 * is no session to reconnect to.
 */
void reactor_reconnect(
    ReactorHandle       *handle,
    reactor_completion_fn completion,
    void                *userdata
);

/*
 * Publish a named track (activate the send slot; attach media separately).
 * result_json is "{}" on success.
 */
void reactor_publish_track(
    ReactorHandle       *handle,
    const char          *name,
    reactor_completion_fn completion,
    void                *userdata
);

/* Deactivate (pause) a named track transceiver. */
void reactor_pause_track(
    ReactorHandle       *handle,
    const char          *name,
    reactor_completion_fn completion,
    void                *userdata
);

/* Re-activate (resume) a named track transceiver. */
void reactor_resume_track(
    ReactorHandle       *handle,
    const char          *name,
    reactor_completion_fn completion,
    void                *userdata
);

/*
 * Bitrate bounds, in bits per second. Pass -1 for any bound that should keep
 * the WebRTC default. -1 is the only value that means that: any other negative
 * fails the operation rather than clearing the bound, since reading a typo as
 * "remove the cap" would be the opposite of what was asked, and would report
 * success for it. Zero is a value like any other and reaches the engine.
 *
 * There are two ceilings and they are conjunctive — the lower one wins:
 *
 *   reactor_set_bitrate       bounds what the whole CONNECTION may allocate.
 *   reactor_set_track_bitrate bounds ONE SENDER's share of that allocation.
 *
 * Raising the connection's ceiling alone will not make a video track exceed
 * 2.5 Mbps. With no per-sender maximum set, WebRTC derives one from the frame
 * size, and that is 2500 kbps for anything above 960x540 — so 720p, 1080p and
 * 4K all cap there. reactor_set_track_bitrate is the one that lifts it.
 *
 * Both are callable before reactor_connect. The bounds are remembered and
 * applied as soon as the peer connection exists, and again on every reconnect,
 * which is the only way start_bps can skip the ramp it exists to skip.
 *
 * result_json is "{}" on success.
 */
void reactor_set_bitrate(
    ReactorHandle       *handle,
    int32_t              min_bps,
    int32_t              start_bps,
    int32_t              max_bps,
    reactor_completion_fn completion,
    void                *userdata
);

/*
 * Per-sender bitrate bounds for one track. See reactor_set_bitrate above for
 * how the two ceilings relate; this is the one that lifts the 2.5 Mbps video
 * default.
 *
 * Once the session has declared its tracks, a name it did not declare fails
 * the operation rather than being remembered for a track that will never
 * exist.
 */
void reactor_set_track_bitrate(
    ReactorHandle       *handle,
    const char          *name,
    int32_t              min_bps,
    int32_t              max_bps,
    reactor_completion_fn completion,
    void                *userdata
);

/*
 * Request a clip of `duration_seconds` length.
 * result_json: { playlist_url, session_id, kind, … }
 */
void reactor_request_clip(
    ReactorHandle       *handle,
    double               duration_seconds,
    reactor_completion_fn completion,
    void                *userdata
);

/*
 * Start a full-session recording.
 * result_json: { playlist_url, session_id, kind, … }
 */
void reactor_request_recording(
    ReactorHandle       *handle,
    reactor_completion_fn completion,
    void                *userdata
);

/*
 * Request the model's command schema.
 * result_json: an OpenAPI document.
 */
void reactor_request_schema(
    ReactorHandle       *handle,
    reactor_completion_fn completion,
    void                *userdata
);

/*
 * A statistics snapshot for the live connection.
 *
 * Asynchronous, unlike the synchronous reads further down, and for a reason
 * worth knowing: the engine collects a report by dispatching onto its own thread
 * and waiting for it, so a synchronous read here would block the caller's thread
 * for however long libwebrtc takes — up to ten seconds in the pathological case.
 *
 * result_json is an object:
 *
 *   {
 *     "rtt_ms":               ms, from the pair carrying the media
 *     "jitter_s":             seconds, on the received video stream
 *     "packet_loss_ratio":    0..1, cumulative, on the received video stream
 *     "incoming_bitrate_bps": measured on that same pair, over the window
 *                             since the previous call
 *     "outgoing_bitrate_bps": likewise
 *     "available_incoming_bitrate_bps": the congestion controller's estimate of
 *                             what the path can carry — not what is flowing
 *     "available_outgoing_bitrate_bps": likewise
 *     "target_bitrate_bps":   what the encoders are aiming at, summed
 *     "frames_per_second":    on the received video stream
 *     "candidate_type":       "host" | "srflx" | "prflx" | "relay" — "relay"
 *                             means the media is going through TURN
 *     "relay_protocol":       "udp" | "tcp" | "tls" when relayed, else null
 *     "candidate_pair_state": "succeeded" | "waiting" | "in-progress" |
 *                             "failed" | "cancelled"
 *     "packets_received", "packets_lost", "packets_sent",
 *     "bytes_received", "bytes_sent":  cumulative counters, summed over streams
 *     "timestamp_ms":         when the sample was taken, Unix ms
 *     "inbound":  [{ssrc, kind, packets_received, packets_lost, bytes_received,
 *                   jitter_s, nack_count, total_decode_time_s,
 *                   frames_per_second, frames_decoded, frames_dropped,
 *                   frame_width, frame_height}, …]
 *     "outbound": [{ssrc, kind, packets_sent, retransmitted_packets_sent,
 *                   bytes_sent, target_bitrate_bps, round_trip_time_s,
 *                   total_round_trip_time_s, fraction_lost, packets_lost,
 *                   frames_per_second, frames_sent, frame_width,
 *                   frame_height}, …]
 *     "candidate_pairs": [{current_round_trip_time_s, total_round_trip_time_s,
 *                          priority, state, nominated, writable,
 *                          available_outgoing_bitrate_bps,
 *                          available_incoming_bitrate_bps, bytes_sent,
 *                          bytes_received, packets_sent, packets_received,
 *                          local_candidate_type, local_relay_protocol}, …]
 *   }
 *
 * A stream's "kind" is "audio", "video" or null.  It is what makes "the video
 * stream's jitter" answerable, and the scalars above take it: jitter, loss and
 * fps come from the received video stream, which is the stream the browser SDK
 * reads.  With no video stream, jitter and loss fall back to the aggregate
 * across receive streams — the browser reports nothing there, and this
 * deliberately does not.
 *
 * Every scalar that can be unknown is present as null rather than omitted, so a
 * binding can tell "the engine has not measured this" from "this SDK does not
 * report it".  The two measured bitrates are derived against the previous call,
 * on that pair's byte counters: the first call after connecting reports
 * null for them, so does a call made less than 200 ms after the last one, and so
 * does one made before ICE has nominated a pair.
 *
 * The pair carrying the media is the one with "nominated" true AND "state"
 * "succeeded".  Both halves matter: a pair stays nominated after it fails, so
 * during an ICE restart the dead pair and the live one are both nominated at
 * once.  A connection gathers many pairs — a plain loopback produces eighteen —
 * and exactly one carries traffic; the rest report zeroes.
 *
 * A pair's byte counters cover everything it carried, RTCP and data channel
 * included, where the per-stream counters are RTP payload for one stream.  A
 * bitrate derived from one will not match a bitrate derived from the other.
 *
 * "packets_lost" is signed.  RFC 3550 allows it to go negative when duplicates
 * arrive; "packet_loss_ratio" floors each stream at zero first, so one stream's
 * duplicates cannot cancel another's real loss.
 *
 * An outbound stream's "round_trip_time_s", "total_round_trip_time_s",
 * "fraction_lost" and "packets_lost" come from the far end's RTCP report about
 * us, so they stay 0 until it has sent one — a zero there means "not measured
 * yet", not a zero-latency link.
 *
 * Fails with INVALID_STATE unless the session is ready — a report of zeroes
 * cannot be told from a connection carrying nothing.
 */
void reactor_get_stats(
    ReactorHandle       *handle,
    reactor_completion_fn completion,
    void                *userdata
);

/*
 * Send an application-scoped command over the data channel and wait for its
 * correlated reply.
 *   name         — command name
 *   args_json    — JSON object, or NULL (treated as {})
 *   uploads_json — JSON object of
 *     {param_name: {upload_id, name, mime_type, size}}, or NULL (no uploads).
 *     Values come from reactor_upload_file / reactor_upload_bytes.
 * result_json: { type, data }, or absent if the handler acknowledged the
 * command but returned no message.
 */
void reactor_send_command(
    ReactorHandle       *handle,
    const char          *name,
    const char          *args_json,     /* nullable */
    const char          *uploads_json,  /* nullable */
    reactor_completion_fn completion,
    void                *userdata
);

/*
 * Upload a local file.
 * result_json: { upload_id, name, mime_type, size }
 */
void reactor_upload_file(
    ReactorHandle       *handle,
    const char          *path,
    reactor_completion_fn completion,
    void                *userdata
);

/*
 * Upload a file already in memory. Same result shape as reactor_upload_file;
 * use this when the caller already has the bytes rather than a filesystem path.
 *   data — at least `len` readable bytes, borrowed for the call only
 */
void reactor_upload_bytes(
    ReactorHandle       *handle,
    const uint8_t       *data,
    size_t               len,
    const char          *name,
    const char          *mime_type,
    reactor_completion_fn completion,
    void                *userdata
);

/* ── Stepped generation ───────────────────────────────────────────────────── */

/*
 * A stepped session (reactor_create_with_options with "generation": "stepped")
 * generates one step per request instead of streaming.  The runtime applies a
 * step's state, then its commands, then any input frames it carries, as
 * separate calls in that order, then runs the step and answers with what the
 * model produced on each output track.  Any part may be empty.  A request
 * that fails the runtime's check changes nothing.  When the model's
 * process_input() turns the step down, the state keys and commands the step
 * carried stay applied, and its frames stay buffered on the model's input
 * tracks, where the next step can read them.  Don't resend them.  A step whose
 * call failed keeps the calls before that one applied.
 *
 * Input frames use the push functions below, unchanged: in a stepped session
 * reactor_push_video_frame* and reactor_push_audio_frame send no RTP (video
 * goes as (H, W, 3) uint8 RGB, audio as planar (channels, samples) int16).
 * Once the session is ready, against a runtime that takes pushed frames, each
 * push is sent to the runtime at once on the data channel, ahead of any step
 * after it, and the runtime never refuses one; a push the channel does not
 * take is dropped and raised as an error event.  Frames pushed before the
 * session is ready, or to an older runtime, are buffered instead: sent ahead of
 * the next push once it can go, or with the next step.  Input tracks get no RTP
 * sender in a stepped session; a step's output frames arrive in its result.
 *
 * The buffer holds at most one data-channel message's worth of frame bytes, as
 * a step can never send more: pushing faster than steps run drops the oldest
 * frames, across tracks.  Once the session's tracks are known, a push to a
 * track the session does not take as input is dropped with a warning.
 */

/* One step's output.  Opaque; owned by the host once delivered. */
typedef struct ReactorStepResult ReactorStepResult;

/*
 * Called exactly once when a step completes.
 *   ok         : 1 on success, 0 on error
 *   result     : on success, a result the callee now OWNS — read it with the
 *                reactor_step_result_* accessors, release it with
 *                reactor_step_result_free(), from any thread, inside the
 *                callback or any time after (after reactor_destroy() too).
 *                NULL on error.
 *   error_json : the usual error object on failure (see reactor_completion_fn);
 *                NULL on success.  Freed after the callback returns.
 */
typedef void (*reactor_step_completion_fn)(
    int                ok,
    ReactorStepResult *result,
    const char        *error_json,
    void              *userdata
);

/*
 * Run one step.
 *   state_json    — nullable (no state).  A JSON object of the model's state
 *                   fields — each key runs as the model's set_<key> command,
 *                   before `commands` — or JSON null.
 *   commands_json — nullable (no commands).  A JSON array of
 *                   [{"command": "name", "data": {…}}, …], run in order; "data"
 *                   may be omitted or null.  Any other key is an error.
 *   completion    — see reactor_step_completion_fn.
 *
 * The runtime answers every step with one result whose failure code names the
 * outcome.  The completion fires once: with the step's result — when it ran,
 * whether it worked or the model reported a failure — or with one of these,
 * the runtime's reason as "message":
 *
 *   step_refused               the request or the model turned the step down.
 *                              A request that fails the runtime's check
 *                              changes nothing.  When the model's
 *                              process_input() turns the step down, its state
 *                              keys and commands stay applied and its frames
 *                              stay buffered on the input tracks for the next
 *                              step.  "entry" names the part at fault, when
 *                              one is.
 *   step_not_ready             the session is not in a running state that can
 *                              take a step yet.  The step did not run.
 *   step_result_too_large      the step ran, but its result does not fit in one
 *                              data-channel message: the smaller of the
 *                              client's max_message_size and the runtime's.
 *   step_command_failed        one of the step's commands failed, so the step
 *                              did not run; the calls before it stay applied.
 *                              "entry" names the call and "command_code" the
 *                              code its handler raised.
 *   step_session_ended         the session ended before the step's result came.
 *   MESSAGE_TOO_LARGE          the request (state + commands + buffered inputs)
 *                              exceeds the data channel's limit.  Nothing was
 *                              sent.
 *   UNSUPPORTED_FRAME_ENCODING the result carries a frame this library cannot
 *                              decode.
 *   DECODE_FAILED              state_json / commands_json malformed, or state /
 *                              a command's data not an object.  Nothing sent.
 *   INVALID_STATE              not a ready stepped session.
 *   DISCONNECTED, REQUEST_TIMEOUT (after step_timeout_seconds).
 *
 * A step that ran but that the model reported as failed is a result, not an
 * error: ok is 1 and reactor_step_result_error() says why.
 *
 * A step refused before it goes out (INVALID_STATE, DECODE_FAILED) keeps the
 * buffered input frames for the next step.  Past those checks they belong to
 * the step whatever its outcome: one whose request cannot be sent
 * (MESSAGE_TOO_LARGE) drops them too, and so does a step refused, before
 * anything is sent, because the buffer's budget cut a track's encoded frames
 * from their keyframe (step_refused).  The checks run and the frames are taken
 * before reactor_step() returns, so a frame pushed after it goes to the next
 * step.
 */
void reactor_step(
    ReactorHandle             *handle,
    const char                *state_json,     /* nullable */
    const char                *commands_json,  /* nullable */
    reactor_step_completion_fn completion,
    void                      *userdata
);

/*
 * Set the codecs a stepped session prefers for its step frames, most preferred
 * first: for every track with a NULL track, or for one track in place of the
 * session-wide order.
 *
 * codecs_json is a JSON array of codec names ("h264", "vp8", "vp9", "av1", in
 * any case), or NULL to go back to the default (H.264, VP9, AV1, VP8).  An
 * empty array with a NULL track turns encoded step frames off: every track
 * carries raw frames.  An empty array for one track goes back to the session's
 * order.  The list is an order, not a limit: the codecs it leaves out follow
 * it, so a runtime without the preferred ones takes another. Of those, the ones
 * this library can encode (input tracks) or decode (output tracks) are offered,
 * and the runtime takes per track the first it shares; a track they share no
 * codec for stays raw.  Whatever the encoding, step results reach the
 * host as decoded RGB frames.
 *
 * Callable before reactor_connect() or during the session; it takes effect on
 * the next connection or reconnect, and the live connection keeps what it
 * negotiated.
 *
 * NULL on success.  On failure (DECODE_FAILED: codecs_json malformed or naming
 * an unknown codec; INVALID_STATE: NULL handle) a heap JSON error object, as
 * reactor_unpublish_track()'s, to free with reactor_free_string(); nothing
 * changed.
 */
char *reactor_set_codec_preference(
    ReactorHandle *handle,
    const char    *track,        /* nullable */
    const char    *codecs_json   /* nullable */
);

/*
 * The encoding each mapped track's step frames take on this connection, as a
 * JSON object of track name to "raw", "h264", "vp8", "vp9" or "av1".  "{}"
 * outside a connected stepped session.  Heap-allocated; free with
 * reactor_free_string().  NULL only if handle is NULL.
 */
char *reactor_step_frame_encodings(ReactorHandle *handle);

/*
 * Drop every input frame buffered for the next step.  Frames already sent to
 * the runtime (see "Stepped generation") are not recalled.  A no-op outside a
 * stepped session.
 */
void reactor_clear_step_inputs(ReactorHandle *handle);

/*
 * Reading a result.  Every accessor accepts a NULL result and out-of-range
 * indexes, answering NULL / 0.  Every pointer returned borrows from the result:
 * valid until reactor_step_result_free(), never to be freed on its own, and the
 * same pointer on every call — reading a frame's data does not copy it.
 *
 * Tracks are in the order the runtime sent them; frames in production order.
 */

/*
 * The step's number in the session, counted from 1: the step of the session's
 * step routes (GET /sessions/{id}/steps/{step}).
 */
uint64_t reactor_step_result_step(const ReactorStepResult *result);

/*
 * Seconds the step's generate() took, or the time the model reported for the
 * step.  0.0 for a null result.
 */
double reactor_step_result_elapsed(const ReactorStepResult *result);

/*
 * Why the step failed, when it ran and the model reported a failure; NULL when
 * it worked.  A step that did not run never has a result: its completion fails
 * with step_refused, step_not_ready or step_command_failed instead.
 */
const char *reactor_step_result_error(const ReactorStepResult *result);

/*
 * What the model returned for the step besides its media, *len bytes, opaque to
 * the transport: the bytes it returned as they are, or a dict it returned
 * encoded as JSON.  It arrives with the step's frames, so a model whose output
 * is data alone needs no output track.  NULL with *len 0 when it returned none;
 * returned but empty data is non-NULL with *len 0.
 */
const uint8_t *reactor_step_result_data(const ReactorStepResult *result, size_t *len);

/*
 * The extra files the model kept with the step, in the order the runtime listed
 * them.  None when it kept none or its result was not saved.  The result names
 * them; it does not carry them: fetch a file's bytes over HTTP from the
 * session's step results (GET /sessions/{id}/steps/{step}), by the step's number
 * and the file's name, as for a streamed session.
 */
uint32_t reactor_step_result_file_count(const ReactorStepResult *result);

/* The file's name, one path segment. */
const char *reactor_step_result_file_name(const ReactorStepResult *result, uint32_t file);

/* The file's media type, guessed from its name. */
const char *reactor_step_result_file_content_type(
    const ReactorStepResult *result, uint32_t file);

/* The file's size in bytes.  0 when out of range. */
uint64_t reactor_step_result_file_size(const ReactorStepResult *result, uint32_t file);

uint32_t reactor_step_result_track_count(const ReactorStepResult *result);

/* The output track's declared name. */
const char *reactor_step_result_track_name(const ReactorStepResult *result, uint32_t track);

/* "video" | "audio" — a static string. */
const char *reactor_step_result_track_kind(const ReactorStepResult *result, uint32_t track);

/*
 * The rate the track's frames play at, as the runtime reported it: frames per
 * second for video, samples per second for audio.  0.0 when the runtime did not
 * say, or when out of range.
 */
double reactor_step_result_track_rate(const ReactorStepResult *result, uint32_t track);

uint32_t reactor_step_result_frame_count(const ReactorStepResult *result, uint32_t track);

/*
 * How the frame travelled on the wire — "raw" today; a static string.  The bytes
 * from reactor_step_result_frame_data() are decoded whatever this says.
 */
const char *reactor_step_result_frame_encoding(
    const ReactorStepResult *result, uint32_t track, uint32_t frame);

/* Element type in NumPy notation: "uint8" for video, "int16" for audio. */
const char *reactor_step_result_frame_dtype(
    const ReactorStepResult *result, uint32_t track, uint32_t frame);

/*
 * The array's shape, *ndim dimensions: (height, width, 3) for video,
 * (channels, samples) for audio.  NULL with *ndim 0 when out of range.
 */
const uint32_t *reactor_step_result_frame_shape(
    const ReactorStepResult *result, uint32_t track, uint32_t frame, uint32_t *ndim);

/*
 * The array's bytes, *len of them: row-major, little-endian for multi-byte
 * elements — product(shape) * sizeof(dtype).  NULL with *len 0 when out of range.
 */
const uint8_t *reactor_step_result_frame_data(
    const ReactorStepResult *result, uint32_t track, uint32_t frame, size_t *len);

/*
 * What the sender attached to the frame, *len bytes, opaque to the transport.
 * NULL with *len 0 when it attached nothing (or out of range); an attached but
 * empty tag is non-NULL with *len 0.
 */
const uint8_t *reactor_step_result_frame_metadata(
    const ReactorStepResult *result, uint32_t track, uint32_t frame, size_t *len);

/*
 * When the sender says the frame was captured, in microseconds.  Returns 1 and
 * writes *capture_time_us, or 0 — leaving it untouched — when the frame carries
 * none (or out of range).
 */
int reactor_step_result_frame_capture_time_us(
    const ReactorStepResult *result, uint32_t track, uint32_t frame, int64_t *capture_time_us);

/* Release a result and everything its accessors returned.  NULL is a no-op. */
void reactor_step_result_free(ReactorStepResult *result);

/* ── Clip download ────────────────────────────────────────────────────────── */

/* Segments written so far, out of how many the clip has. */
typedef void (*reactor_progress_fn)(uint32_t done, uint32_t total, void *userdata);

/*
 * Download a clip's HLS segments into one playable file at `out_path`.
 *
 * Reactor does not host clips: the playlist names the fragments and it is on the
 * caller to fetch and assemble them.  That assembly is here rather than in each
 * binding because it has three rules that each cost a shipped bug to learn:
 *
 *   - The init segment is a comment line.  `#EXT-X-MAP:URI="…"` carries the
 *     `ftyp`/`moov` every fragment is parsed against, so a parser that skips `#`
 *     lines writes a file no player opens.  It is fetched first and written first.
 *   - A segment can be presigned on another host, and a presigned URL *rejects* an
 *     Authorization header rather than ignoring it.  The token goes same-origin
 *     only.
 *   - A 202 is not an error.  It means the chunk holding the end of the window has
 *     not closed, and it closes because the model keeps generating — so the bound
 *     on waiting is the session, not a number of seconds.
 *
 *   handle                — nullable.  Given one, the wait ends as soon as that
 *                           session can no longer produce the clip: once it is
 *                           gone a 202 is a 202 forever.  Only its state is read,
 *                           and through a clone taken before this returns, so
 *                           destroying it mid-download is safe.
 *   playlist_url          — from a clip's result_json.
 *   jwt                   — nullable; needed for a coordinator-hosted playlist.
 *   out_path              — file to create.  Opened before the first segment is
 *                           fetched, so an unwritable path fails early.
 *   predicted_ready_at_ms — the runtime's own prediction, in Unix milliseconds, as
 *                           carried by the clip.  The grace below is measured from
 *                           there, not from this call: a clip expected in ten
 *                           seconds with five of grace gets fifteen.  0 when the
 *                           runtime offered none, which runs the grace from now.
 *   ready_timeout_seconds — grace past that prediction.  Negative waits as long as
 *                           the session lives, which is the only sane answer for a
 *                           model generating slower than real time; an infinity
 *                           asks for the same.  A NaN comes back through
 *                           `completion` as an error.
 *   local                 — non-zero to accept a dev coordinator's certificate.
 *   progress              — nullable.  Called after each segment is written, on
 *                           the download's own thread; blocking it delays this
 *                           download and nothing else.
 *   completion            — result_json is {"path", "bytes", "segments"}.
 *
 * As with reactor_fetch_jwt, the completion is *not* bounded by
 * reactor_destroy(): a download outlives the handle it was given one of.  Keep
 * its context alive until the completion fires, which it does exactly once.
 */
void reactor_download_clip(
    ReactorHandle        *handle,      /* nullable */
    const char           *playlist_url,
    const char           *jwt,         /* nullable */
    const char           *out_path,
    double                predicted_ready_at_ms,
    double                ready_timeout_seconds,
    int                   local,
    reactor_progress_fn   progress,    /* nullable */
    reactor_completion_fn completion,
    void                 *userdata
);

/* ── Synchronous operations ───────────────────────────────────────────────── */

/*
 * Deactivate a sendonly track (sync — no network round trip, only a local
 * status check and a fire-and-forget notification).
 *
 * NULL on success. On failure, a heap JSON error object
 * ({"code","message","recoverable","status","operation","retry_after_ms"} —
 * the same shape every completion reports) that the caller must free with
 * reactor_free_string().
 */
char *reactor_unpublish_track(
    ReactorHandle *handle,
    const char    *name
);

/*
 * Current status string.  Points to a static string; never NULL.
 * Valid until the next call to any reactor_* function on this handle
 * (or forever — all returned values are actually static literals).
 */
const char *reactor_status(ReactorHandle *handle);

/*
 * Current session ID, heap-allocated.  Caller must free with
 * reactor_free_string().  Returns NULL when no session is active.
 */
char *reactor_session_id(ReactorHandle *handle);

/*
 * The tracks the runtime declared, as a JSON array of
 * [{"name":…,"kind":"video"|"audio","direction":"sendonly"|"recvonly"}] —
 * the same entries on_capabilities carries, readable at any time.  An entry
 * also has "streams": true when the track takes streams (experimental), which
 * a runtime that supports them sets on every input track.
 *
 * "[]" before the session is accepted and after it is torn down, so a caller can
 * tell "no tracks yet" from a name it does not recognise.  Heap-allocated; free
 * with reactor_free_string().  NULL only if handle is NULL.
 */
char *reactor_tracks(ReactorHandle *handle);

/*
 * Names of the currently paused tracks, as a JSON array of strings, sorted.
 * Recvonly tracks resume automatically once connected, so this is empty on a
 * healthy session until the caller pauses something.  Heap-allocated; free with
 * reactor_free_string().  NULL only if handle is NULL.
 */
char *reactor_paused_tracks(ReactorHandle *handle);

/*
 * Free a string returned by reactor_session_id(), reactor_tracks(),
 * reactor_paused_tracks(), reactor_unpublish_track(),
 * reactor_set_codec_preference() or reactor_step_frame_encodings(), or stored in
 * reactor_create_with_options()'s error_out.
 */
void reactor_free_string(char *s);

/*
 * Push a raw video frame into a named sendonly track.
 *   track_name — name of the sendonly video track
 *   data       — BGRA pixels (B, G, R, A bytes), width * height * 4 bytes total
 *   width      — frame width in pixels
 *   height     — frame height in pixels
 * No-op if handle is NULL, track_name is NULL, data is NULL, or the named
 * track has no attached video source.
 *
 * In a stepped session this and the two variants below hand the frame, with
 * its metadata and capture time, to the runtime over the data channel instead,
 * or buffer it for the next reactor_step(); see "Stepped generation".
 */
void reactor_push_video_frame(
    ReactorHandle *handle,
    const char    *track_name,
    const uint8_t *data,
    uint32_t       width,
    uint32_t       height
);

/*
 * Push a BGRA frame tagged with `user_data`, which reaches the far end as that
 * frame's metadata (see reactor_on_frame_fn's user_data parameter).
 *
 * The bytes are sent as-is — JSON, protobuf or anything else is between the
 * caller and the model.  A tag is dropped unless the peer declared that it reads
 * them, so tagging is safe whatever the far end supports.
 *
 * `user_data` may be NULL with `user_data_len` 0, which is identical to
 * reactor_push_video_frame().  Same buffer requirements as that function:
 * `data` must hold width * height * 4 bytes.
 */
void reactor_push_video_frame_with_metadata(
    ReactorHandle *handle,
    const char    *track_name,
    const uint8_t *data,
    uint32_t       width,
    uint32_t       height,
    const uint8_t *user_data,   /* nullable with user_data_len 0 */
    uint32_t       user_data_len
);

/*
 * The engine's monotonic clock, in microseconds — the epoch
 * reactor_push_video_frame_with_metadata_at() reads its capture time in.
 *
 * Read it once per unit of produced media and stamp every track with that one
 * value: tracks are synchronised by sharing a capture time, not by reaching the
 * encoder at the same moment.  Unrelated to time(2)'s epoch — a UNIX timestamp is
 * not a substitute.  Takes no handle.
 */
int64_t reactor_time_micros(void);

/*
 * Mark the moment the binding hands the video frame its on_frame callback is
 * delivering to the app: the frame's "delivery" stage in client stats ends
 * here rather than when the callback started.  Call it once, from inside the
 * callback, on its thread, right before the app's handler runs; anywhere else
 * it does nothing.  Takes no handle.
 */
void reactor_frame_delivered(void);

/*
 * Push a BGRA frame stamped with the caller's own capture time, in microseconds,
 * read from reactor_time_micros(), optionally tagged with `user_data`.
 *
 * Without a capture time a frame is stamped as it is pushed, so several tracks
 * capturing one moment arrive stamped microseconds apart.  Pass the same
 * `capture_time_us` for every track of one capture and the far end reads them as
 * the one moment they are.
 *
 * Stamping and tagging are independent: `user_data` may be NULL with
 * `user_data_len` 0.  Same buffer requirements as the functions above: `data`
 * must hold width * height * 4 bytes.
 */
void reactor_push_video_frame_with_metadata_at(
    ReactorHandle *handle,
    const char    *track_name,
    const uint8_t *data,
    uint32_t       width,
    uint32_t       height,
    const uint8_t *user_data,   /* nullable with user_data_len 0 */
    uint32_t       user_data_len,
    int64_t        capture_time_us
);

/*
 * The connection a frame push belongs to.  A binding reads it as the app hands
 * it a frame, before its own work, and passes it to
 * reactor_push_video_frame_timed(), so a reconnect during that work leaves the
 * frame with the connection it was pushed on: the frame is dropped rather than
 * sent into the new connection.  0 for a NULL handle.
 */
uint64_t reactor_push_begin(ReactorHandle *handle);

/*
 * Push a BGRA frame the binding has already spent `binding_ms` milliseconds on
 * since the app handed it over, so the binding's own copy or conversion counts
 * toward the frame's "submit" stage in client stats; `generation` is what
 * reactor_push_begin() returned then.  Tagged with `user_data` when
 * `user_data_len` is not 0, and stamped with `capture_time_us` (as
 * reactor_push_video_frame_with_metadata_at()) when `has_capture_time` is not
 * 0.  Same buffer requirements as the functions above.
 */
void reactor_push_video_frame_timed(
    ReactorHandle *handle,
    const char    *track_name,
    const uint8_t *data,
    uint32_t       width,
    uint32_t       height,
    const uint8_t *user_data,   /* nullable with user_data_len 0 */
    uint32_t       user_data_len,
    int            has_capture_time,
    int64_t        capture_time_us,
    double         binding_ms,
    uint64_t       generation
);

/* Values of a step frame's `encoding`, the wire's FrameEncoding. */
#define REACTOR_FRAME_ENCODING_H264 2

/*
 * Stepped: push one encoded video frame as reactor_push_video_frame() does,
 * its `data_len` bytes as they are.  `encoding` is a REACTOR_FRAME_ENCODING_*
 * value; `width` and `height` are the frame it decodes to.  A track's encoded
 * frames are decoded as one stream, so push them in decode order, starting at
 * a keyframe.  A pushed frame that does not decode raises an
 * input_decode_failed error event whose "track" names the track, whose next
 * frame must then be a keyframe; a step whose buffered frames do not decode is
 * refused.  Tagged with
 * `user_data` when `user_data_len` is not 0, and stamped with `capture_time_us`
 * (as reactor_push_video_frame_with_metadata_at()) when `has_capture_time` is
 * not 0.  An unknown encoding, an empty frame, or a push outside a stepped
 * session is dropped with a warning.
 */
void reactor_push_step_encoded_video_frame(
    ReactorHandle *handle,
    const char    *track_name,
    int            encoding,
    const uint8_t *data,
    size_t         data_len,
    uint32_t       width,
    uint32_t       height,
    const uint8_t *user_data,   /* nullable with user_data_len 0 */
    uint32_t       user_data_len,
    int            has_capture_time,
    int64_t        capture_time_us
);

/*
 * Push interleaved i16 PCM audio into a named sendonly track.
 *   track_name          — name of the sendonly audio track
 *   data                — interleaved i16 PCM samples (little-endian)
 *   samples_per_channel — number of samples per channel in this call
 *   sample_rate         — capture rate: 8000, 16000, 24000, 32000, 44100 or 48000 Hz
 *   num_channels        — 1 (mono) or 2 (stereo)
 * No-op if handle is NULL, track_name is NULL, data is NULL, or the named
 * track has no attached audio source. Unsupported formats are logged and dropped.
 * data must contain samples_per_channel * num_channels readable i16 values.
 *
 * Arbitrary chunk sizes are assembled into 10 ms blocks, then WebRTC resamples
 * to the negotiated send format. Pace pushes at the capture rate. A format
 * change discards any buffered partial block; disconnect discards all tails.
 * The synthetic audio device is still shared by all local audio tracks.
 *
 * In a stepped session the samples are pushed as reactor_push_video_frame()
 * pushes a frame, as one planar int16 frame per push.  The step frame carries no sample
 * rate, so push at the rate the model's track declares.
 */
void reactor_push_audio_frame(
    ReactorHandle  *handle,
    const char     *track_name,
    const int16_t  *data,
    uint32_t        samples_per_channel,
    uint32_t        sample_rate,
    uint32_t        num_channels
);

/* ── Streams ──────────────────────────────────────────────────────────────── */

/*
 * Experimental: the reactor_open_stream and reactor_input_stream_* functions
 * may change in a minor release.
 *
 * A stream is a run of frames to one input track of the model, with a start
 * and an end, sent on the data channel as fast as the client has them: one
 * reply of speech, say, which a talking-avatar model renders as it arrives.
 * The model reads each frame tagged with the stream's id, then an end frame.
 * Streams work in streamed and stepped sessions; in a stepped session a
 * stream's frames keep their place among the steps sent around them.
 *
 * The runtime takes streams on an input track whose reactor_tracks() entry
 * has "streams": true (reactor-runtime 3.13.0 or later).  A stream needs no
 * reactor_publish_track(): its first frames give the track to this client.
 * Up to four streams can be open on a track at once.
 *
 * Every call is synchronous.  A write hands its frames to the data channel
 * and returns null, or returns a heap JSON error object, the shape every
 * completion reports, which the caller frees with reactor_free_string(); a
 * write that fails sends nothing.  The first write sets an audio stream's
 * rate and channels, and every later write must match.  A stream ends with
 * reactor_input_stream_end(), or with its connection: after a reconnect its
 * writes fail with INVALID_STATE.  When the runtime refuses a stream, on_error
 * reports stream_refused with the stream's "stream_id", and every later write
 * and end on its handle returns stream_refused.
 *
 * Calls on one stream from several threads are taken one at a time.
 */

/* A stream on one input track. */
typedef struct ReactorInputStream ReactorInputStream;

/*
 * Open a stream on the input track track_name.  Sends nothing.
 *
 * Returns the stream, to release with reactor_input_stream_free(), or NULL
 * with a JSON error object in error_out when error_out is not NULL (free it
 * with reactor_free_string()): INVALID_STATE when the session is not ready,
 * the track is not one of its input tracks, or the runtime takes no streams
 * on it.
 */
ReactorInputStream *reactor_open_stream(
    ReactorHandle  *handle,
    const char     *track_name,
    char          **error_out
);

/*
 * The stream's id: what the model reads in each frame's metadata, and what
 * a stream_refused error names.  Borrowed: valid until
 * reactor_input_stream_free(), never freed by the caller.  NULL only if
 * stream is NULL.
 */
const char *reactor_input_stream_id(const ReactorInputStream *stream);

/*
 * Send interleaved int16 PCM: samples_per_channel frames of num_channels
 * channels (1 to 8) at sample_rate (8000 to 192000 Hz).  The runtime mixes it
 * to mono and resamples it to the track's rate.  Audio larger than one
 * data-channel message is sent as several.
 *
 * NULL on success; on failure a JSON error object, and nothing sent:
 * INVALID_STATE for a video track, a format out of range or different from
 * the first write's, no samples, a stream that has ended or whose connection
 * closed; stream_refused for a refused stream; DISCONNECTED while the session
 * is not ready.  data must hold samples_per_channel * num_channels values.
 */
char *reactor_input_stream_write_audio(
    ReactorInputStream *stream,
    const int16_t      *data,
    uint32_t            samples_per_channel,
    uint32_t            sample_rate,
    uint32_t            num_channels
);

/*
 * Send one picture: len bytes of BGRA (B, G, R, A), width * height * 4,
 * stamped with capture_time_us when has_capture_time is not zero.  The model
 * reads it as RGB with the stream's metadata.
 *
 * NULL on success; on failure a JSON error object, and nothing sent, as
 * reactor_input_stream_write_audio(), plus INVALID_STATE for an audio track
 * or a len that is not width * height * 4, and MESSAGE_TOO_LARGE for a
 * picture larger than one data-channel message, which cannot be split.
 */
char *reactor_input_stream_write_video(
    ReactorInputStream *stream,
    const uint8_t      *data,
    size_t              len,
    uint32_t            width,
    uint32_t            height,
    int                 has_capture_time,
    int64_t             capture_time_us
);

/*
 * End the stream: the model reads its end frame after its last one.  A
 * stream that sent nothing, or has ended, returns NULL and sends nothing.
 * NULL on success; on failure a JSON error object and the stream stays open
 * (stream_refused for a refused stream, DISCONNECTED while the session is not
 * ready).
 */
char *reactor_input_stream_end(ReactorInputStream *stream);

/*
 * Release the stream.  One that sent frames and has not ended is ended
 * first, best effort.  stream must not be in use by another call, and must
 * not be used again.
 */
void reactor_input_stream_free(ReactorInputStream *stream);

/* ── Robot ────────────────────────────────────────────────────────────────── */

/*
 * Experimental: the reactor_robot_* and reactor_operator_* functions, and the
 * wire messages of the policy models they talk to, may change in a minor
 * release.
 *
 * A robot sends what it observes — camera frames and its state — to a policy
 * model, and receives actions back.  Every observation is a capture with one
 * stamp, capture_time_us, read once from the robot's clock; the model pairs
 * frames and state by it, and every actions message names the stamp of the
 * capture it answers.
 *
 * Calls that can fail return one of the REACTOR_ROBOT_* statuses and, when
 * error_out is not NULL, store a message there; release it with
 * reactor_free_string().
 *
 * The actions callback runs on one thread of the SDK, never yours, once per
 * actions message, in the order they arrived and one call at a time.  Every
 * callback set, and its user_data, stays callable until reactor_robot_destroy()
 * returns 0 — the same teardown rule as reactor_destroy().
 *
 * A robot may have the SDK run its loop: give a reader for each camera with
 * reactor_robot_camera() and one for the state with reactor_robot_state(),
 * then reactor_robot_start() and reactor_robot_stop().  Readers are callbacks
 * too, kept to the same teardown rule.
 *
 * The SDK may also play the actions with reactor_robot_execute(), tell why the
 * robot holds with reactor_robot_on_hold(), and follow the robot's connection,
 * which it reconnects on its own, with reactor_robot_on_connection(); the same
 * teardown rule again.
 */

typedef struct ReactorRobot        ReactorRobot;
typedef struct ReactorRobotConnect ReactorRobotConnect;
typedef struct ReactorCapture      ReactorCapture;
typedef struct ReactorEpisodeRun   ReactorEpisodeRun;
typedef struct ReactorRobotSet     ReactorRobotSet;

#define REACTOR_ROBOT_OK               0
/* A null pointer, a string that is not UTF-8, JSON that does not parse, a
 * configuration with a missing or unknown key, or a refused frame or state. */
#define REACTOR_ROBOT_INVALID_ARGUMENT 1
/* The robot's session is no longer ready. */
#define REACTOR_ROBOT_NOT_CONNECTED    2
/* A camera the model does not declare, or the robot did not publish. */
#define REACTOR_ROBOT_UNKNOWN_CAMERA   3
/* The session, the transport, a publish or the data channel failed, or the
 * model refused the client's role or answered its join with something the
 * SDK cannot read. */
#define REACTOR_ROBOT_CORE_ERROR       4
/* A wait ended at its timeout and the work goes on: wait again, or cancel. */
#define REACTOR_ROBOT_PENDING          6
/* The work was cancelled before it finished. */
#define REACTOR_ROBOT_CANCELLED        7

/* RGB, three bytes per pixel, rows top to bottom, no padding. */
#define REACTOR_PIXEL_FORMAT_RGB8 0

/*
 * The actions of one step.  Borrowed for the duration of the callback: copy
 * what you keep.
 */
typedef struct ReactorRobotActions {
    uint64_t           step;               /* counted from 0 in the session */
    int64_t            capture_time_us;    /* stamp of the capture observed */
    const double      *chunk;              /* rows * columns values, row-major */
    size_t             rows;               /* at least 1 */
    size_t             columns;            /* at least 1 */
    double             dt_ms;              /* between two rows; above zero */
    const char *const *names;              /* columns names, or NULL if unnamed */
    const char        *extra_json;         /* JSON object; "{}" when nothing */
    double             generate_ms;
    double             observation_age_ms;
    uint64_t           episode_id;         /* from 1 in the session; 0 when the
                                              model runs no episodes */
} ReactorRobotActions;

typedef void (*reactor_robot_on_actions_fn)(const ReactorRobotActions *actions, void *user_data);

/* What became of a capture sent with reactor_robot_send_pending(). */
#define REACTOR_PENDING_ACTIONS       0  /* its actions came */
#define REACTOR_PENDING_SKIPPED       1  /* a newer capture was answered first */
#define REACTOR_PENDING_FAILED        2  /* the policy failed on its step; stepped:
                                            its step request or result failed */
#define REACTOR_PENDING_OTHER_EPISODE 3  /* its chunk was of another episode */
#define REACTOR_PENDING_DISCONNECTED  4  /* the robot disconnected first */

/*
 * The outcome of one capture.  Borrowed for the duration of the callback:
 * copy what you keep.
 */
typedef struct ReactorPendingOutcome {
    int64_t                    capture_time_us;
    int                        outcome;        /* REACTOR_PENDING_* */
    const ReactorRobotActions *actions;        /* with ACTIONS; NULL otherwise */
    int64_t                    answered_capture_time_us; /* with SKIPPED, the newer
                                                  stamp answered; else capture_time_us */
    uint64_t                   step;           /* with FAILED, the step; else 0 */
    uint64_t                   episode_id;     /* with OTHER_EPISODE, the chunk's
                                                  episode (0: none); else 0 */
    const char                *message;        /* why there are no actions (with
                                                  FAILED, the policy's error); ""
                                                  with ACTIONS; never NULL */
} ReactorPendingOutcome;

typedef void (*reactor_robot_on_pending_fn)(const ReactorPendingOutcome *outcome, void *user_data);

/*
 * A camera frame a reader hands back.  data stays the reader's own: the SDK
 * copies it as soon as the reader returns.
 */
typedef struct ReactorRobotFrame {
    uint32_t       format;   /* REACTOR_PIXEL_FORMAT_RGB8 */
    uint32_t       width;
    uint32_t       height;
    const uint8_t *data;     /* width * height * 3 bytes */
    size_t         len;      /* bytes at data */
} ReactorRobotFrame;

/* A camera's reader: fill *frame_out and return 1; 0 for no frame this tick;
 * negative when the read failed. */
typedef int (*reactor_robot_read_frame_fn)(ReactorRobotFrame *frame_out, void *user_data);

/* The state's reader: store a NUL-terminated JSON object, kept readable until
 * it returns, in *state_json_out and return 1; 0 for no state this tick;
 * negative when the read failed. */
typedef int (*reactor_robot_read_state_fn)(const char **state_json_out, void *user_data);

/*
 * Start connecting a robot, without waiting, and store the pending connect in
 * *connect_out.
 *
 * config_json is a JSON object:
 *   api_url  string, required
 *   model    string, required
 *   jwt      string or null (null for a local runtime)
 *   local    bool, default false: talk to a local runtime's HTTP API
 *   cameras  array of camera track names; empty (default) = every video input
 *   mode     "streamed" (default): each capture goes out as it is sent, its
 *            frames as video and its state as an observe message; or
 *            "stepped": each capture is one step request, one step in flight
 *            at a time, the newest capture waiting for it in a slot of one
 *   readers  array of the cameras you give a reader with reactor_robot_camera()
 *            once connected; each must be a camera the robot publishes, or the
 *            connect fails with REACTOR_ROBOT_UNKNOWN_CAMERA
 *   set      object of the model's fields to set as the robot connects, each as
 *            its set_<field> command, and again at every connect; one the
 *            model refuses fails the connect with REACTOR_ROBOT_CORE_ERROR
 *   action_timeout_ms
 *            number, default 1000: how long the robot waits for its next
 *            chunk before it holds with no_actions; null never holds for it
 *   reconnect
 *            true (default): once the session is lost, reconnect 250 ms
 *            later, doubling the wait up to 5 s, for as long as it takes;
 *            false: never; or an object of initial_ms, max_ms and
 *            max_attempts overriding some of that
 * An unknown key is refused with REACTOR_ROBOT_INVALID_ARGUMENT, and nothing
 * is started.
 *
 * The connect runs on the library's threads: it starts a session, waits until
 * it is ready, joins it as robot and publishes the cameras, trying again after
 * each failure of the moment (the network, a session not ready in time, a
 * server error) until the session is ready.  Every other failure is reported
 * by reactor_robot_connect_wait().  The robot resumes none of the model's
 * outputs, so it receives no media.  Release the connect with
 * reactor_robot_connect_free().
 */
int reactor_robot_connect(const char *config_json, ReactorRobotConnect **connect_out, char **error_out);

/*
 * Wait for connect for at most timeout_ms milliseconds (negative: for as long
 * as it takes; 0: only look), and on success store its robot in *robot_out,
 * to release with reactor_robot_destroy().  The robot is handed out once; a
 * later wait returns REACTOR_ROBOT_INVALID_ARGUMENT.  A failure is returned
 * again by every later wait.
 *
 * REACTOR_ROBOT_PENDING when it still runs at the timeout (it goes on);
 * REACTOR_ROBOT_CANCELLED once it was cancelled; REACTOR_ROBOT_UNKNOWN_CAMERA
 * for a camera, to publish or with a reader, the model does not declare, or
 * one with a reader the robot does not publish (the message names it and the
 * cameras it could be); REACTOR_ROBOT_CORE_ERROR when the session, the
 * transport, a publish, the join or a field to set failed for good.
 * *robot_out is untouched on error.  Do not call from inside a callback of
 * this library.
 */
int reactor_robot_connect_wait(ReactorRobotConnect *connect, int64_t timeout_ms, ReactorRobot **robot_out, char **error_out);

/*
 * Cancel connect: the attempt running stops where it stands and what it
 * started is disconnected; its wait then returns REACTOR_ROBOT_CANCELLED.  A
 * connect that already ended keeps its outcome.  NULL is accepted.
 */
void reactor_robot_connect_cancel(ReactorRobotConnect *connect);

/*
 * Release connect, cancelling it if it still runs.  A robot it connected and
 * nobody took is disconnected and released.  NULL is accepted.  Not while
 * another thread waits on it.
 */
void reactor_robot_connect_free(ReactorRobotConnect *connect);

/*
 * The id of the robot's session, for an operator to join, heap-allocated.
 * Caller must free with reactor_free_string().  NULL when robot is NULL or
 * its session has ended.
 */
char *reactor_robot_session_id(ReactorRobot *robot);

/*
 * The media the robot received since it connected: the video frames and the
 * audio frames its transport decoded, on every output.  Both stay at zero
 * unless something resumed an output on the robot's connection.
 * REACTOR_ROBOT_INVALID_ARGUMENT when robot or an out pointer is NULL; the
 * out values are then untouched.
 */
int reactor_robot_media_received(ReactorRobot *robot, uint64_t *video_frames_out, uint64_t *audio_frames_out);

/* Microseconds on the robot's clock: monotonic, never negative, one clock per
 * process.  Every capture is stamped from it. */
int64_t reactor_robot_clock_now_us(void);

/*
 * Start a capture stamped now.  NULL when robot is NULL.  Send it with
 * reactor_robot_send() or release it with reactor_capture_free().
 */
ReactorCapture *reactor_robot_capture_begin(ReactorRobot *robot);

/* The capture's stamp in microseconds; -1 when capture is NULL. */
int64_t reactor_capture_time_us(const ReactorCapture *capture);

/*
 * Add the frame of camera `track`.  data holds len bytes in `format`
 * (REACTOR_PIXEL_FORMAT_RGB8: width * height * 3) and is copied before this
 * returns.  The frame carries the capture's stamp, or *capture_time_us when
 * that is not NULL (a hardware stamp already on the robot's clock).
 * REACTOR_ROBOT_INVALID_ARGUMENT for an unknown format, an empty image, a
 * buffer of the wrong size, a negative stamp or a second frame for the same
 * track; the capture is then unchanged.
 */
int reactor_capture_frame(
    ReactorCapture *capture,
    const char     *track,
    uint32_t        format,
    uint32_t        width,
    uint32_t        height,
    const uint8_t  *data,
    size_t          len,
    const int64_t  *capture_time_us,
    char          **error_out
);

/* Set the robot's state, a JSON object, replacing any set before.  It carries
 * the capture's stamp. */
int reactor_capture_state_json(ReactorCapture *capture, const char *state_json, char **error_out);

/* Release a capture that will not be sent.  NULL is accepted. */
void reactor_capture_free(ReactorCapture *capture);

/*
 * Send a capture without waiting; consumes it whether or not the send succeeds.
 * Frames are queued for their cameras' encoders (two per camera; a full queue
 * drops its oldest frame) and the state goes on the data channel, all under
 * the capture's stamp.  Never blocks on an encoder.
 * REACTOR_ROBOT_NOT_CONNECTED or REACTOR_ROBOT_UNKNOWN_CAMERA: nothing was sent.
 * REACTOR_ROBOT_CORE_ERROR: the state was refused; the frames were queued.
 */
int reactor_robot_send(ReactorRobot *robot, ReactorCapture *capture, char **error_out);

/*
 * Send a capture as reactor_robot_send() does, and hand what becomes of it to
 * on_done, once: its actions (the first whose stamp is the capture's), or why
 * it gets none.  The actions reach the actions callback all the same.  NULL
 * on_done sends as reactor_robot_send() does.
 * on_done runs on a thread of the SDK, never yours, and may call back into the
 * library.  It is not called when the send fails, nor once
 * reactor_robot_destroy() began: end the waits still open yourself then.
 * Every on_done, and its user_data, stays callable until
 * reactor_robot_destroy() returns 0.  Statuses as reactor_robot_send().
 */
int reactor_robot_send_pending(ReactorRobot *robot, ReactorCapture *capture, reactor_robot_on_pending_fn on_done, void *user_data, char **error_out);

/*
 * Set the callback that receives the actions, replacing the one before; NULL
 * stops delivery.  Actions arriving while none is set are dropped.  The
 * callback may send captures and set another callback.
 * REACTOR_ROBOT_INVALID_ARGUMENT when robot is NULL.
 */
int reactor_robot_on_actions(ReactorRobot *robot, reactor_robot_on_actions_fn callback, void *user_data);

/*
 * One row of a chunk, handed over when it is due.  Borrowed for the duration
 * of the callback: copy what you keep.
 */
typedef struct ReactorRobotActionRow {
    uint64_t      step;             /* the chunk's step, from 0 in the session */
    size_t        index;            /* the row's index in its chunk, from 0 */
    size_t        rows;             /* rows in the chunk */
    const double *values;           /* columns values */
    size_t        columns;          /* at least 1 */
    int64_t       due_us;           /* capture_time_us + index * dt_ms */
    int64_t       capture_time_us;  /* stamp of the capture observed */
    double        dt_ms;
    uint64_t      episode_id;       /* 0 when the model runs no episodes */
} ReactorRobotActionRow;

typedef void (*reactor_robot_execute_fn)(const ReactorRobotActionRow *row, void *user_data);

/*
 * Set the callback that plays the actions, one row at a time, each when it is
 * due on the robot's clock (reactor_robot_clock_now_us()), replacing the one
 * before.  A row whose time passed is skipped; a chunk of a later step
 * replaces the rows not yet played; a chunk of an older step is ignored.  It
 * runs on a thread of the SDK of its own, one row at a time, each chunk before
 * the actions callback gets it: hand the row to the robot and return.  Once
 * every row of a chunk was reached, the robot reports how many played with
 * executed {step, rows}, when its role may send it.  The rows still queued are
 * dropped when the connection is lost.
 * REACTOR_ROBOT_INVALID_ARGUMENT for a NULL robot or callback.
 */
int reactor_robot_execute(ReactorRobot *robot, reactor_robot_execute_fn callback, void *user_data);

/*
 * Report that the robot played `rows` rows of the newest chunk it received,
 * for a robot that plays its chunks itself; *step_out gets that chunk's step.
 *
 * Use it only when the robot does NOT play its chunks with
 * reactor_robot_execute(): it takes each chunk from the actions callback or a
 * sent capture's actions and plays it its own way, as a simulator stepping
 * through the chunk, or a controller handed the whole chunk, does.
 * reactor_robot_execute() reports each chunk it plays already, so a robot
 * that set it is refused here.  Call it once per chunk, when the robot is done
 * with it and before it sends the next capture: a model whose policy waits for
 * the robot (trigger = "executed") takes no next observation until then.
 * `rows` counts the rows played from the chunk's first row on, not the rows
 * received.  Never waits for the model.
 *
 * REACTOR_ROBOT_INVALID_ARGUMENT for a NULL robot or step_out, a robot whose
 * chunks reactor_robot_execute() plays, or no chunk received yet in the
 * session.  REACTOR_ROBOT_NOT_CONNECTED before the robot joined or once it
 * disconnected.  REACTOR_ROBOT_CORE_ERROR when the robot's role may not send
 * executed (the model takes no report) or the data channel refused it.
 * Nothing is sent on error, and *step_out is untouched.
 */
int reactor_robot_executed(ReactorRobot *robot, uint64_t rows, uint64_t *step_out, char **error_out);

/*
 * A hold, as it started.  Borrowed for the duration of the callback: copy
 * what you keep.
 */
typedef struct ReactorRobotHold {
    const char *reason;     /* no_actions, actions_failed, disconnected,
                               episode_ended or policy_disabled */
    int64_t     since_us;   /* on the robot's clock */
    int64_t     last_step;  /* newest step handed on before it; -1 if none */
    const char *detail;     /* for a person to read, or NULL */
} ReactorRobotHold;

typedef void (*reactor_robot_on_hold_fn)(const ReactorRobotHold *hold, void *user_data);

/*
 * Set the callback that hears of each time the robot holds, replacing the one
 * before; NULL stops delivery.  Called once per hold, with the reason it
 * started for; the hold ends at the next chunk.  It runs on a thread of the
 * SDK of its own, one call at a time: bring the robot to rest and return.
 * REACTOR_ROBOT_INVALID_ARGUMENT when robot is NULL.
 */
int reactor_robot_on_hold(ReactorRobot *robot, reactor_robot_on_hold_fn callback, void *user_data);

/*
 * A step of the robot's connection.  Borrowed for the duration of the
 * callback: copy what you keep.
 */
typedef struct ReactorRobotConnectionEvent {
    const char *state;       /* connected, disconnected, reconnecting,
                                reconnected or failed */
    uint32_t    attempt;     /* reconnect attempt, from 1 since the loss;
                                0 for connected and disconnected */
    const char *session_id;  /* the session connected to, or lost; or NULL */
    const char *detail;      /* for a person to read, or NULL */
} ReactorRobotConnectionEvent;

typedef void (*reactor_robot_on_connection_fn)(const ReactorRobotConnectionEvent *event, void *user_data);

/*
 * Set the callback that hears of each step of the robot's connection,
 * replacing the one before; NULL stops delivery.  A robot whose session stops
 * being ready holds with disconnected and reconnects as its configuration's
 * reconnect says: it resumes the same session, or starts a new one when the
 * runtime no longer keeps it, then joins, sets its fields and publishes its
 * cameras again; the frames it had queued are dropped, so each camera's first
 * frame on the new connection is a keyframe of a fresh capture.  The callback
 * hears disconnected, reconnecting before each attempt, then reconnected, or
 * failed once the robot gave up and is disconnected.  It runs on a thread of
 * the SDK of its own, one call at a time, in order.
 * REACTOR_ROBOT_INVALID_ARGUMENT when robot is NULL.
 */
int reactor_robot_on_connection(ReactorRobot *robot, reactor_robot_on_connection_fn callback, void *user_data);

/*
 * Start an episode and store its id (from 1 in the session) in
 * *episode_id_out.  Blocks until the model announced it.
 *
 * start_json is NULL, for an episode with nothing asked of it, or a JSON
 * object, every key optional:
 *   task      string: the task the policy is asked to perform
 *   seed      integer
 *   metadata  object kept with the episode
 * An unknown key is refused.
 *
 * Until it ends, the actions callback gets only chunks of this episode; one
 * of an earlier episode still on its way is dropped.
 * REACTOR_ROBOT_NOT_CONNECTED before the robot joined its session.
 * REACTOR_ROBOT_CORE_ERROR: the role may not start episodes, the model refused
 * (an episode already runs, a field it cannot take), or announced none.
 * Do not call from inside a callback of this library.
 */
int reactor_robot_start_episode(ReactorRobot *robot, const char *start_json, uint64_t *episode_id_out, char **error_out);

/*
 * End episode episode_id, as aborted when aborted is not 0, if it still runs.
 * Stores 1 in *ended_out when this call ended it, 0 when it no longer ran
 * (the model's step limit, another client or a reset ended it): nothing is
 * sent then, so an episode started since is never ended in its place.
 * Blocks until the model announced the end; from then on the actions
 * callback gets no chunk of it.  Statuses as reactor_robot_start_episode().
 * Do not call from inside a callback of this library.
 */
int reactor_robot_end_episode(ReactorRobot *robot, uint64_t episode_id, int aborted, int *ended_out, char **error_out);

/*
 * Prepare to run episode episode_id of robot until it ends, for at most
 * max_steps steps when it is 0 or more, or with no limit of the robot's own
 * when it is negative.  Nothing is sent until reactor_episode_run_wait().
 * NULL when robot is NULL.  The run holds the robot on its own: wait on it
 * with no lock on the robot handle, and release it with
 * reactor_episode_run_free(); it may outlive the robot.
 */
ReactorEpisodeRun *reactor_robot_episode_run(ReactorRobot *robot, uint64_t episode_id, int64_t max_steps);

/*
 * Run the episode until it ends, and store how it turned out in
 * *result_json_out, a JSON object to release with reactor_free_string():
 * episode_id, result (as the model announced it), steps (as the model
 * counted them), duration_ms and reached_max_steps.  It ends by the model,
 * another client, or the robot: once the actions callback returned from the
 * episode's max_steps-th chunk, the robot ends it with end_episode, not as
 * aborted.  Of several runs of one episode, only the first to reach its
 * max_steps sends end_episode, and only it reports reached_max_steps, when
 * that command ended the episode.  Captures sent meanwhile, from another thread, are what make the
 * policy step.  An episode that already ended, if it is the newest that did,
 * returns at once.
 * REACTOR_ROBOT_INVALID_ARGUMENT for a NULL run or result_json_out, or an
 * episode that neither runs nor is the newest that ended;
 * REACTOR_ROBOT_NOT_CONNECTED when the robot is not connected or loses its
 * session first (reactor_robot_destroy() ends the wait so);
 * REACTOR_ROBOT_CORE_ERROR when ending it at max_steps failed.
 * Do not call from inside a callback of this library.
 */
int reactor_episode_run_wait(ReactorEpisodeRun *run, char **result_json_out, char **error_out);

/* Release a run.  NULL is accepted. */
void reactor_episode_run_free(ReactorEpisodeRun *run);

/*
 * Store in *steps_json_out the steps of episode episode_id the model still
 * keeps, read from the step results of the newest session robot connected
 * to: a JSON array, in order, of each step's step.json with its "number" in
 * the step results (its folder, counted from 1) and a "files" array of the
 * files it kept (name, content_type, size).  Release it with
 * reactor_free_string().  The model keeps each step for 300 s; a step that
 * kept no step.json, as one whose generate() raised, is left out.  Blocks on
 * HTTP requests.
 * REACTOR_ROBOT_INVALID_ARGUMENT for a NULL robot or steps_json_out;
 * REACTOR_ROBOT_NOT_CONNECTED when the robot never connected;
 * REACTOR_ROBOT_CORE_ERROR when the session has no step results, a request
 * failed, or a file is malformed.
 * Do not call from inside a callback of this library.
 */
int reactor_robot_episode_steps(ReactorRobot *robot, uint64_t episode_id, char **steps_json_out, char **error_out);

/*
 * Copy every file the steps of episode episode_id kept into the directory
 * dir, which must not exist or be empty, and store what was recorded in
 * *recording_json_out, a JSON object to release with reactor_free_string():
 * path, session_id, episode (its episode.json, with how it ended when the
 * robot heard it end), cameras and steps (their numbers in the step results,
 * which name their folders, in order).  The
 * directory outlives the step results, and `reactor-robot export` turns it
 * into a LeRobot dataset or an MCAP file.  Blocks on HTTP requests.
 * REACTOR_ROBOT_INVALID_ARGUMENT for a NULL robot, dir or recording_json_out,
 * or a dir that holds anything; REACTOR_ROBOT_NOT_CONNECTED when the robot
 * never connected; REACTOR_ROBOT_CORE_ERROR when the episode has no step
 * left, a request failed, a file is malformed, or writing failed (dir may
 * then hold part of the recording).
 * Do not call from inside a callback of this library.
 */
int reactor_robot_episode_record(ReactorRobot *robot, uint64_t episode_id, const char *dir, char **recording_json_out, char **error_out);

/*
 * Read camera `name` with callback at each tick of reactor_robot_start(),
 * replacing the reader it had.  The reader runs on a thread of the SDK of its
 * own, one read at a time, and must return within half a period or its frame
 * is left out of that tick; the frame it hands back is copied as soon as it
 * returns.  A frame the capture refuses is logged and left out; a negative
 * return is counted as failed.  A run already started keeps its readers.
 * REACTOR_ROBOT_INVALID_ARGUMENT for a NULL robot, name or callback; a camera
 * the robot does not publish is refused by reactor_robot_start().
 */
int reactor_robot_camera(ReactorRobot *robot, const char *name, reactor_robot_read_frame_fn callback, void *user_data, char **error_out);

/*
 * Read the robot's state with callback at each tick of reactor_robot_start(),
 * replacing the reader it had; as reactor_robot_camera().  The JSON it hands
 * back is parsed as soon as it returns, and must be an object.
 * REACTOR_ROBOT_INVALID_ARGUMENT for a NULL robot or callback.
 */
int reactor_robot_state(ReactorRobot *robot, reactor_robot_read_state_fn callback, void *user_data, char **error_out);

/*
 * Set fields of the model, fields_json a JSON object of each field and its
 * value: each goes as its set_<field> command, with {<field>: value}.  They
 * are recorded, sent again at every connect, and sent now, in order; blocks
 * until the model took them.
 * REACTOR_ROBOT_INVALID_ARGUMENT for a NULL robot, JSON that is not an object,
 * or a field with no name (nothing is recorded); REACTOR_ROBOT_NOT_CONNECTED
 * once the robot is no longer connected; REACTOR_ROBOT_CORE_ERROR for a field
 * the robot's role may not set, as one the model does not have, or that the
 * model refused (the fields after it are not sent; all stay recorded).
 * Do not call from inside a callback of this library.
 */
int reactor_robot_set(ReactorRobot *robot, const char *fields_json, char **error_out);

/*
 * Begin setting fields of the model as reactor_robot_set() does, and return at
 * once with the set on its way in *set_out.  The fields are recorded and the
 * set takes its turn before this returns: sets reach the model in the order
 * they were begun, after the fields a connect sends.
 * REACTOR_ROBOT_INVALID_ARGUMENT for a NULL robot or set_out, or JSON that is
 * not an object (nothing recorded; *set_out untouched).  Any other failure is
 * the set's own, returned by reactor_robot_set_wait().
 */
int reactor_robot_set_begin(ReactorRobot *robot, const char *fields_json, ReactorRobotSet **set_out, char **error_out);

/*
 * Wait for a set for at most timeout_ms (negative: for as long as it takes; 0:
 * only look).  REACTOR_ROBOT_PENDING when it is still on its way (it goes on);
 * REACTOR_ROBOT_CANCELLED once cancelled; otherwise as reactor_robot_set().
 * Every later wait returns the same.  Do not call from inside a callback of
 * this library.
 */
int reactor_robot_set_wait(ReactorRobotSet *set, int64_t timeout_ms, char **error_out);

/* Cancel a set: it stops waiting at once and sends no field after the one on
 * its way, which is not rolled back; the fields stay recorded.  A set that
 * already ended keeps its outcome.  NULL is accepted. */
void reactor_robot_set_cancel(ReactorRobotSet *set);

/* Release a set, cancelling it if it is still on its way.  NULL is accepted. */
void reactor_robot_set_free(ReactorRobotSet *set);

/*
 * Start the robot's loop on a thread of the SDK and return at once.  At hz
 * ticks a second, or the rate the model states when hz is 0, each tick stamps
 * one capture, reads every camera and the state into it in parallel, each
 * within half a period, and sends it as reactor_robot_send() does.  The ticks
 * never drift; those the loop fell a whole period behind on are skipped.  The
 * actions reach the actions callback.  Runs until reactor_robot_stop() or
 * reactor_robot_destroy(); reactor_robot_run_wait() waits until it ended.
 * REACTOR_ROBOT_INVALID_ARGUMENT for a NULL robot, hz below zero or NaN, hz 0
 * for a model that states no rate, no reader, or a run already running;
 * REACTOR_ROBOT_NOT_CONNECTED once the robot is no longer connected;
 * REACTOR_ROBOT_UNKNOWN_CAMERA for a reader of a camera it did not publish.
 */
int reactor_robot_start(ReactorRobot *robot, double hz, char **error_out);

/* Stop the robot's loop, if it runs, without waiting: no tick fires after the
 * one in flight.  REACTOR_ROBOT_INVALID_ARGUMENT when robot is NULL. */
int reactor_robot_stop(ReactorRobot *robot);

/*
 * Store what the robot's newest loop did in *stats_json_out, a JSON object to
 * release with reactor_free_string(), or the JSON null before it ever ran:
 * running (until the loop left its last tick, which a stopped run may still
 * be in), hz, ticks, missed_ticks, sent, send_errors, empty_ticks, and
 * readers (cameras first, then the state), each with kind ("camera" or
 * "state"), name (the camera, or null), read, empty, late, busy and failed.
 * REACTOR_ROBOT_INVALID_ARGUMENT for a NULL robot or stats_json_out.
 */
int reactor_robot_run_stats(ReactorRobot *robot, char **stats_json_out, char **error_out);

/*
 * Wait until the robot's newest run ended, for at most timeout_ms (negative:
 * for as long as it takes; 0: only look): until its loop left its last tick,
 * which reactor_robot_stop() does not wait for.  Its statistics are final from
 * then on.  A robot that never ran has nothing to wait for.
 * REACTOR_ROBOT_PENDING when it still runs at the timeout;
 * REACTOR_ROBOT_INVALID_ARGUMENT for a NULL robot.  Do not call from inside a
 * callback of this library.
 */
int reactor_robot_run_wait(ReactorRobot *robot, int64_t timeout_ms, char **error_out);

/*
 * Disconnect and release a robot; its loop, if one runs, stops first.  Blocks
 * while a callback in flight (the actions callback or a reader) returns, then
 * while the session ends.  0: no callback runs or will start, so release
 * your callback context.  -1: a callback is still running (wedged, or this was
 * called from inside it); keep the context alive.  NULL returns 0.
 */
int reactor_robot_destroy(ReactorRobot *robot);

/* ── Operator ─────────────────────────────────────────────────────────────── */

/*
 * An operator joins the session a robot started, by its id, and watches what
 * the model shows.  A model shows each camera it reads on an output of its
 * own, the camera's view, named <camera>_view.  The runtime starts every
 * output paused; an operator resumes only what it watches.
 *
 * Calls return the REACTOR_ROBOT_* statuses and store messages in error_out
 * as the robot's calls do.
 */

typedef struct ReactorOperator ReactorOperator;

/* A name to watch is neither a camera of the model with a view nor one of its
 * outputs. */
#define REACTOR_ROBOT_UNKNOWN_TRACK    5

/*
 * Join a robot's running session and wait until it is ready.  Blocks.
 *
 * config_json is a JSON object:
 *   api_url     string, required
 *   session_id  string, required: the session to join
 *   jwt         string or null: the token that authorizes joining (null for a
 *               local runtime)
 *   local       bool, default false: talk to a local runtime's HTTP API
 *   frame_window_ms
 *               number >= 0, default 2000: how far back, in capture time, the
 *               frames of each watched view are kept to join actions to
 * An unknown key is refused.
 *
 * The frames decoded on the watched camera views feed the operator, for
 * reactor_operator_on_actions() to join.
 *
 * Every output stays paused until reactor_operator_watch().  On success stores
 * the operator in *operator_out; otherwise leaves it untouched.
 * Do not call from inside a callback of this library.
 */
int reactor_operator_connect(const char *config_json, ReactorOperator **operator_out, char **error_out);

/*
 * Watch exactly the tracks names_json names (a JSON array of strings) and
 * pause every other output.  A camera's name watches its view, <camera>_view;
 * any other name must be an output, and watches it; [] pauses everything.
 * Blocks until every pause and resume is sent.  On success, when
 * watched_json_out is not NULL, stores the outputs now resumed there as a JSON
 * array in the model's order; release it with reactor_free_string().
 * REACTOR_ROBOT_NOT_CONNECTED or REACTOR_ROBOT_UNKNOWN_TRACK: no track changed.
 * REACTOR_ROBOT_CORE_ERROR: a pause or resume failed; those before it took
 * effect.
 */
int reactor_operator_watch(
    ReactorOperator *op,
    const char      *names_json,
    char           **watched_json_out,
    char           **error_out
);

/*
 * A frame of a watched camera's view.  Borrowed for the duration of the
 * callback: copy what you keep.
 */
typedef struct ReactorViewFrame {
    const char    *track;            /* the camera's name */
    uint32_t       width;
    uint32_t       height;
    const uint8_t *data;             /* BGRA, 4 bytes per pixel, no padding */
    size_t         len;              /* bytes at data */
    int64_t        capture_time_us;  /* the actions' capture_time_us */
} ReactorViewFrame;

/*
 * A step's actions joined to the frames of the capture it observed.  Borrowed
 * for the duration of the callback: copy what you keep.
 */
typedef struct ReactorOperatorActions {
    ReactorRobotActions      actions;
    const ReactorViewFrame  *frames;         /* one per watched camera found,
                                                by name; NULL when none */
    size_t                   frame_count;
    const char *const       *missing;        /* watched cameras with no frame of
                                                the observation (lost, never
                                                arrived, too old), by name;
                                                NULL when none */
    size_t                   missing_count;
} ReactorOperatorActions;

typedef void (*reactor_operator_on_actions_fn)(const ReactorOperatorActions *actions, void *user_data);

/*
 * Set the callback that receives the model's actions, each joined to the
 * frames of the capture its step observed; NULL stops delivery.  For each
 * watched camera, the frame stamped with the actions' capture_time_us is
 * looked up among that view's frames of the last frame_window_ms: found, it
 * is in frames; otherwise the camera is in missing.
 *
 * Runs on one SDK thread, never the caller's, once per actions message, in
 * the order they arrived, one call at a time.  Up to 64 actions wait for it;
 * one more drops the oldest.  Actions arriving while no callback is set are
 * dropped.  The callback and user_data stay callable until
 * reactor_operator_destroy() returns 0.
 * REACTOR_ROBOT_INVALID_ARGUMENT when op is NULL.
 */
int reactor_operator_on_actions(ReactorOperator *op, reactor_operator_on_actions_fn callback, void *user_data);

typedef void (*reactor_operator_on_episode_fn)(const char *boundary_json, void *user_data);

/*
 * Set the callback that receives each boundary of an episode the model
 * announces; NULL stops delivery.  boundary_json is a JSON object borrowed
 * for the call: {"type": "episode_started", episode_id, task, seed,
 * metadata} or {"type": "episode_ended", episode_id, result, reason,
 * detail, steps, duration_ms}; absent fields are null.
 *
 * Runs on the thread of the actions callback, one call at a time.
 * Boundaries and actions are delivered in the order received from the model:
 * an episode's start before its first actions, but actions of an episode may
 * still arrive after its end.  A boundary is never dropped to make
 * room for actions; one arriving while no callback is set is dropped.  The
 * callback and user_data stay callable until reactor_operator_destroy()
 * returns 0.  REACTOR_ROBOT_INVALID_ARGUMENT when op is NULL.
 */
int reactor_operator_on_episode(ReactorOperator *op, reactor_operator_on_episode_fn callback, void *user_data);

/*
 * Start an episode and store its id in *episode_id_out.  start_json is NULL
 * or a JSON object with task (string), seed (integer) and metadata (object),
 * each optional.  Blocks until the model announced it.
 *
 * REACTOR_ROBOT_CORE_ERROR: the role may not start episodes, the model refused
 * (an episode already runs, a field it cannot take), or announced none.
 */
int reactor_operator_start_episode(ReactorOperator *op, const char *start_json, uint64_t *episode_id_out, char **error_out);

/*
 * End the episode running, whichever it is.  end_json is NULL, declaring
 * nothing (the model records it as aborted), or a JSON object with result
 * ("success", "failure" or "aborted"), detail (string) and episode_id (the
 * episode to end, and no other that started since), each optional.
 * Blocks until the model announced the end; the robot hears it as any other
 * end and plays no chunk of the episode after it.
 *
 * When ended_json_out is not NULL, stores there the end as
 * reactor_operator_on_episode() hands it over, heap-allocated (release with
 * reactor_free_string()), or NULL when no episode ran.
 * REACTOR_ROBOT_CORE_ERROR: the role may not end episodes, the model refused
 * for another reason than no episode running, or announced no end.
 */
int reactor_operator_end_episode(ReactorOperator *op, const char *end_json, char **ended_json_out, char **error_out);

/*
 * Leave the session and release an operator; the session goes on.  Blocks
 * while a callback in flight returns, then while the operator leaves.
 * 0: no callback runs or will start, so release your callback context.
 * -1: a callback is still running (wedged, or this was called from inside
 * it); keep the context alive.  NULL returns 0.
 */
int reactor_operator_destroy(ReactorOperator *op);

#ifdef __cplusplus
}
#endif

#endif /* REACTOR_FFI_H */
