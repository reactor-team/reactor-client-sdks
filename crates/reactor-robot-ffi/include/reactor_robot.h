/* reactor_robot.h — C API for the Reactor Robot SDK
 *
 * Build the shared library:
 *   cargo build -p reactor-robot-lib --release
 *
 * macOS : target/release/libreactor_robot.dylib
 * Linux : target/release/libreactor_robot.so
 * Windows: target/release/reactor_robot.dll
 *
 * The robot and the operator of a policy model's session, apart from the
 * generic client of reactor_ffi.h.  The library needs nothing of
 * libreactor_ffi: it carries its own async runtime and its own libwebrtc, and
 * a process may load both libraries.  The threading and teardown rules of
 * reactor_ffi.h apply here as stated below.
 *
 * Strings
 * ───────
 * A string this library returns for you to release — an error_out message,
 * or a JSON or text result — is released with reactor_robot_free_string(),
 * never with reactor_free_string of libreactor_ffi.
 */

#ifndef REACTOR_ROBOT_H
#define REACTOR_ROBOT_H

#ifdef __cplusplus
extern "C" {
#endif

#include <stddef.h>
#include <stdint.h>

/* ── ABI version ──────────────────────────────────────────────────────────── */

/*
 * The version of this ABI, as a monotonic integer.
 *
 * REACTOR_ROBOT_ABI_VERSION is what the header you compile against says;
 * reactor_robot_abi_version() is what the library you load says.  Compare
 * them at startup and refuse to run when they differ: a declaration that
 * changed still links and still resolves, and then misbehaves at the call.
 *
 * It is bumped when an existing declaration below changes or is removed, not
 * when a function is added.  It continues the numbering of REACTOR_ABI_VERSION
 * in reactor_ffi.h, whose library carried these functions up to version 6.
 */
/*
 * 7: reactor_robot_execute_fn returns an int: REACTOR_ROBOT_ROW_PLAYED for a
 *    row the robot played, any other value for one it did not.
 *    reactor_episodes_run_wait() takes a timeout_ms, and stores the episodes
 *    that finished also when the run stopped on an error.
 *    ReactorRobotActions ends with capture_to_action_ms and
 *    has_capture_to_action_ms.
 *    A capture whose step worked and has no actions ends with
 *    REACTOR_PENDING_NO_ACTIONS, not REACTOR_PENDING_FAILED.
 */
#define REACTOR_ROBOT_ABI_VERSION 7

uint32_t reactor_robot_abi_version(void);

/* ── Strings ──────────────────────────────────────────────────────────────── */

/*
 * Release a string this library returned for you to release.  NULL is a
 * no-op.  Passing any other pointer, or one already released, is undefined
 * behaviour.
 */
void reactor_robot_free_string(char *s);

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
 * reactor_robot_free_string().
 *
 * The actions callback runs on one thread of the SDK, never yours, once per
 * actions message, in the order they arrived and one call at a time.  Every
 * callback set, and its user_data, stays callable until reactor_robot_destroy()
 * returns 0 — the same teardown rule as reactor_destroy in reactor_ffi.h.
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
typedef struct ReactorEpisodesRun  ReactorEpisodesRun;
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
/* A command the client's role may not send, as the model's joined lists
 * them: nothing was sent. */
#define REACTOR_ROBOT_COMMAND_NOT_ALLOWED 8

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
    double             capture_to_action_ms;     /* from the capture on the robot
                                                    to the chunk sent, across both
                                                    clocks; valid only when
                                                    has_capture_to_action_ms */
    int                has_capture_to_action_ms; /* 1 when the runtime sent it; 0
                                                    before the robot reported its
                                                    clock offset, or from a
                                                    runtime that does not */
} ReactorRobotActions;

typedef void (*reactor_robot_on_actions_fn)(const ReactorRobotActions *actions, void *user_data);

/* What became of a capture sent with reactor_robot_send_pending(). */
#define REACTOR_PENDING_ACTIONS       0  /* its actions came */
#define REACTOR_PENDING_SKIPPED       1  /* a newer capture was answered first */
#define REACTOR_PENDING_FAILED        2  /* the policy failed on its step; stepped:
                                            its step request or result failed */
#define REACTOR_PENDING_OTHER_EPISODE 3  /* its chunk was of another episode */
#define REACTOR_PENDING_DISCONNECTED  4  /* the robot disconnected first */
#define REACTOR_PENDING_NO_ACTIONS    5  /* stepped: its step worked and has no
                                            actions; not a failure */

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
 *   role     string, default "robot": the role of the model's to join the
 *            session as; whatever its name, the model's joined must let it
 *            step the policy (step true), or the connect fails with
 *            REACTOR_ROBOT_CORE_ERROR and a message that names the role
 * An unknown key is refused with REACTOR_ROBOT_INVALID_ARGUMENT, and nothing
 * is started.
 *
 * The connect runs on the library's threads: it starts a session, waits until
 * it is ready, joins it as its role and publishes the cameras, trying again after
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
 * Caller must free with reactor_robot_free_string().  NULL when robot is NULL or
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
 * that is not NULL (a hardware stamp already on the robot's clock).  More
 * frames of one track, each with its own stamp, are its past frames.  Only a
 * stepped robot sends those; reactor_robot_send() refuses them otherwise.
 * REACTOR_ROBOT_INVALID_ARGUMENT for an unknown format, an empty image, a
 * buffer of the wrong size, a negative stamp or a second frame for the same
 * track and stamp; the capture is then unchanged.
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

/* What a reactor_robot_execute_fn returns for a row the robot played.  Any
 * other value says the row did not play: it counts as failed, not played, and
 * the chunk's executed report leaves it out. */
#define REACTOR_ROBOT_ROW_PLAYED 0

typedef int (*reactor_robot_execute_fn)(const ReactorRobotActionRow *row, void *user_data);

/*
 * Set the callback that plays the actions, one row at a time, each when it is
 * due on the robot's clock (reactor_robot_clock_now_us()), replacing the one
 * before.  A row whose time passed is skipped; a chunk of a later step
 * replaces the rows not yet played; a chunk of an older step is ignored.  It
 * runs on a thread of the SDK of its own, one row at a time, each chunk before
 * the actions callback gets it: hand the row to the robot and return
 * REACTOR_ROBOT_ROW_PLAYED, or any other value when the robot could not play
 * it; playback goes on with the next row either way, unless the callback calls
 * reactor_robot_halt().  Once
 * every row of a chunk was reached, the robot reports how many played with
 * executed {step, rows}, when its role may send it.  The rows still queued are
 * dropped when the connection is lost, and when another episode starts.
 * REACTOR_ROBOT_INVALID_ARGUMENT for a NULL robot or callback.
 */
int reactor_robot_execute(ReactorRobot *robot, reactor_robot_execute_fn callback, void *user_data);

/*
 * Halt the playback of reactor_robot_execute(): the rows not played yet are
 * dropped, and no chunk plays until reactor_robot_resume(), across episodes
 * and reconnects.  The robot stays connected, and the actions callback still
 * gets every chunk: a robot that plays from there asks reactor_robot_halted().
 *
 * A row the execute callback already has goes on.  This waits for it for at
 * most timeout_ms (negative: as long as it takes; 0: not at all).  *quiet_out,
 * unless NULL, gets 1 when no row is with the callback any more, else 0, and
 * always 0 when called from that callback, where it never waits.
 *
 * The hold callback hears halted, with detail (NULL for none).  This is no
 * emergency stop: it stops what the SDK plays, not the motors.  Not for a
 * signal handler, as it takes locks.
 * REACTOR_ROBOT_INVALID_ARGUMENT when robot is NULL.
 */
int reactor_robot_halt(ReactorRobot *robot, const char *detail, int64_t timeout_ms, int *quiet_out);

/*
 * End the halt.  The robot moves again with the first chunk computed from a
 * capture taken after this call.  The model hears now how many rows of the
 * newest chunk played.  Does nothing when the playback was not halted.
 * REACTOR_ROBOT_INVALID_ARGUMENT when robot is NULL.
 */
int reactor_robot_resume(ReactorRobot *robot);

/* Store 1 in *halted_out while the playback is halted, 0 otherwise.
 * REACTOR_ROBOT_INVALID_ARGUMENT for a NULL robot or halted_out. */
int reactor_robot_halted(ReactorRobot *robot, int *halted_out);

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
                               episode_ended, policy_disabled or halted */
    int64_t     since_us;   /* on the robot's clock */
    int64_t     last_step;  /* newest step handed on before it; -1 if none */
    const char *detail;     /* for a person to read, or NULL */
} ReactorRobotHold;

typedef void (*reactor_robot_on_hold_fn)(const ReactorRobotHold *hold, void *user_data);

/*
 * Set the callback that hears of each time the robot holds, replacing the one
 * before; NULL stops delivery.  Called once per hold, with the reason it
 * started for; the hold ends at the next chunk, or, when it is halted, at the
 * first one after reactor_robot_resume().  It runs on a thread of the
 * SDK of its own, one call at a time: bring the robot to rest and return.
 * Only halted and disconnected stop the rows of the chunk playing: call
 * reactor_robot_halt() first to have the robot to yourself.
 * REACTOR_ROBOT_INVALID_ARGUMENT when robot is NULL.
 */
int reactor_robot_on_hold(ReactorRobot *robot, reactor_robot_on_hold_fn callback, void *user_data);

typedef void (*reactor_robot_on_episode_fn)(const char *boundary_json, void *user_data);

/*
 * Set the callback that receives each episode boundary of the robot's
 * session, whoever started or ended the episode; NULL stops delivery.  The
 * JSON, borrowed for the call, is as reactor_operator_on_episode() hands it:
 * a start ("episode_started": episode_id, task, seed, metadata) or an end
 * ("episode_ended": episode_id, result, reason, detail, steps, duration_ms).
 * It runs on the thread of the actions callback, in the order the model sent
 * boundaries and actions; each boundary is handed once, the start of an
 * episode the robot started itself included.  The callback and user_data stay
 * callable until reactor_robot_destroy() returns 0.
 * REACTOR_ROBOT_INVALID_ARGUMENT when robot is NULL.
 */
int reactor_robot_on_episode(ReactorRobot *robot, reactor_robot_on_episode_fn callback, void *user_data);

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
 * End episode episode_id with how it turned out.  end_json is NULL, recorded
 * as aborted, or a JSON object with result ("success", "failure" or
 * "aborted") and detail (string), each optional; an unknown key is refused.
 * Otherwise as reactor_robot_end_episode().
 */
int reactor_robot_end_episode_with(ReactorRobot *robot, uint64_t episode_id, const char *end_json, int *ended_out, char **error_out);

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
 * *result_json_out, a JSON object to release with reactor_robot_free_string():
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
 * Called before each episode of reactor_robot_episodes_run(), with its index
 * from 0.  Return 0 to go on; anything else stops the run before that
 * episode starts.  To say why, store in *error_out a NUL-terminated message
 * kept readable until the callback returns; it is copied.
 */
typedef int (*reactor_robot_before_each_fn)(size_t index, const char **error_out, void *user_data);

/*
 * Prepare to run count episodes of robot in a row, each started with
 * start_json (NULL, or a JSON object as reactor_robot_start_episode() reads
 * it) and run for at most max_steps steps when it is 0 or more, or with no
 * limit of the robot's own when it is negative.  Stores the run in *run_out;
 * nothing is sent until reactor_episodes_run_wait().  The run holds the
 * robot on its own, as a ReactorEpisodeRun does; release it with
 * reactor_episodes_run_free(); it may outlive the robot.
 *
 * before_each, when not NULL, is called with user_data and the index of each
 * episode before it starts, to set the scene: on the thread that waits, so
 * the episode starts once it returns, and outside any lock or task of this
 * library, so it may call this library's blocking functions on the robot.
 * It runs only while the robot's callbacks may: never once
 * reactor_robot_destroy() began, which waits for one in flight.  It and
 * user_data must stay callable until the run's last
 * reactor_episodes_run_wait() returns, or reactor_episodes_run_free().
 * REACTOR_ROBOT_INVALID_ARGUMENT for a NULL robot or run_out, or a
 * start_json that does not parse; *run_out is then untouched.
 */
int reactor_robot_episodes_run(
    ReactorRobot                 *robot,
    const char                   *start_json,
    size_t                        count,
    int64_t                       max_steps,
    reactor_robot_before_each_fn  before_each,
    void                         *user_data,
    ReactorEpisodesRun          **run_out,
    char                        **error_out
);

/*
 * Run the episodes in a row for at most timeout_ms milliseconds (negative: for
 * as long as it takes; 0: only look), and store how each that finished turned
 * out in *results_json_out, a JSON array to release with
 * reactor_robot_free_string(): one object per episode, in order, as
 * reactor_episode_run_wait() reports one.  Before each, before_each is called
 * on the thread that waits; the episode then starts and runs as
 * reactor_episode_run_wait() runs it.  The first error stops the run: the
 * episodes after it are not run, and one whose before_each stopped the run is
 * never started.  reactor_episodes_run_cancel() stops it too.  However the run
 * stops early, it attempts to end the episode in progress as aborted.  If
 * ending it fails, the original run error is preserved and the episode may
 * remain running.
 *
 * The run moves on only while a thread waits on it: wait in short slices to
 * stay responsive, as a binding that handles Ctrl-C does.
 *
 * REACTOR_ROBOT_PENDING at the timeout: the run goes on with the next wait,
 * and *results_json_out is untouched.
 * REACTOR_ROBOT_CANCELLED when before_each returned anything but 0 (the
 * message names the episode and holds before_each's own, if any) or the run
 * was cancelled; REACTOR_ROBOT_NOT_CONNECTED when the robot was destroyed
 * before an episode's before_each; otherwise as reactor_robot_start_episode()
 * and reactor_episode_run_wait().  On all of these, *results_json_out holds
 * the episodes that finished before the run stopped, perhaps none.
 * REACTOR_ROBOT_INVALID_ARGUMENT for a NULL run or results_json_out, or a run
 * already waited on to its end; *results_json_out is then untouched.
 * Do not call from inside a callback of this library.
 */
int reactor_episodes_run_wait(ReactorEpisodesRun *run, int64_t timeout_ms, char **results_json_out, char **error_out);

/*
 * Cancel a run of episodes, from any thread, also while another waits on it:
 * the episode in progress stops and no other starts.  A before_each or a
 * start_episode in flight finishes first.  The run then attempts to end the
 * episode in progress as aborted, and its wait returns REACTOR_ROBOT_CANCELLED
 * with the episodes that finished before; wait on it to its end to know the
 * abort attempt finished.  If ending the episode fails, the original outcome
 * is preserved and the episode may remain running.  A run that already ended
 * keeps its outcome.  NULL is accepted.
 */
void reactor_episodes_run_cancel(ReactorEpisodesRun *run);

/*
 * Release a run of episodes.  NULL is accepted.  A run not waited on to its
 * end is cancelled and finishes in the background: it attempts to end the
 * episode in progress as aborted, and calls before_each no more.  If ending
 * it fails, the episode may remain running.
 */
void reactor_episodes_run_free(ReactorEpisodesRun *run);

/*
 * Store in *steps_json_out the steps of episode episode_id the model still
 * keeps, read from the step results of the newest session robot connected
 * to: a JSON array, in order, of each step's step.json with its "number" in
 * the step results (its folder, counted from 1) and a "files" array of the
 * files it kept (name, content_type, size).  Release it with
 * reactor_robot_free_string().  The model keeps each step for 300 s; a step that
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
 * *recording_json_out, a JSON object to release with reactor_robot_free_string():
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
 * one in flight.  It stops the captures, not the robot: chunks received or on
 * their way still play until reactor_robot_halt().  REACTOR_ROBOT_INVALID_ARGUMENT when robot is NULL. */
int reactor_robot_stop(ReactorRobot *robot);

/*
 * Store what the robot's newest loop did in *stats_json_out, a JSON object to
 * release with reactor_robot_free_string(), or the JSON null before it ever ran:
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
 *   role        string, default "operator": the role of the model's to join
 *               the session as; whatever its name, the model's joined must
 *               not let it step the policy (step false), or the connect fails
 *               with REACTOR_ROBOT_CORE_ERROR and a message that names the role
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
 * array in the model's order; release it with reactor_robot_free_string().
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
 * A frame of a watched output: in ReactorOperatorActions, a camera's view;
 * handed to reactor_operator_on_frame(), any watched output.  Borrowed for
 * the duration of the callback: copy what you keep.
 */
typedef struct ReactorViewFrame {
    const char    *track;            /* the camera's name; for an output that
                                        is no camera's view, its name */
    uint32_t       width;
    uint32_t       height;
    const uint8_t *data;             /* BGRA, 4 bytes per pixel, no padding */
    size_t         len;              /* bytes at data */
    int64_t        capture_time_us;  /* in actions, the actions' stamp;
                                        otherwise the frame's, -1 for none */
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

typedef void (*reactor_operator_on_frame_fn)(const ReactorViewFrame *frame, void *user_data);

/*
 * Set the callback that receives the frames of the watched outputs; NULL
 * stops delivery.  For a camera's view, frame->track is the camera's name and
 * frame->capture_time_us the stamp its metadata carries, or -1 when it carries
 * none; for any other output, track is the output's name and capture_time_us
 * is -1.  An output not watched delivers nothing.  The frame is borrowed for
 * the call: copy what you keep.
 *
 * Runs on one SDK thread, never the caller's and not the actions callback's,
 * in the order the frames arrived, one call at a time.  Up to 64 frames (128
 * MiB) wait for it; one more drops the oldest, so a slow callback sees fewer
 * frames, not older ones.  Frames arriving while no callback is set are
 * dropped.  The callback and user_data stay callable until
 * reactor_operator_destroy() returns 0.
 * REACTOR_ROBOT_INVALID_ARGUMENT when op is NULL.
 */
int reactor_operator_on_frame(ReactorOperator *op, reactor_operator_on_frame_fn callback, void *user_data);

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
 * reactor_robot_free_string()), or NULL when no episode ran.
 * REACTOR_ROBOT_CORE_ERROR: the role may not end episodes, the model refused
 * for another reason than no episode running, or announced no end.
 */
int reactor_operator_end_episode(ReactorOperator *op, const char *end_json, char **ended_json_out, char **error_out);

/*
 * The commands op may send with reactor_operator_send_command(), as the
 * model's joined lists them for its role, in that order, without join: a JSON array of
 * strings, heap-allocated (release with reactor_robot_free_string()), stored in
 * *commands_json_out.  [] once the operator left its session.
 */
int reactor_operator_commands(ReactorOperator *op, char **commands_json_out, char **error_out);

/*
 * Send command, with data_json (NULL for {}, or a JSON object), to the model,
 * and wait for its reply.  Only the commands reactor_operator_commands()
 * lists are sent, and never join.
 *
 * When reply_json_out is not NULL, stores there the message the model answered
 * with, {"type": ..., "data": ...}, heap-allocated (release with
 * reactor_robot_free_string()), or NULL when it took the command and answered with
 * no message, as a generated set_<field> does.
 * REACTOR_ROBOT_COMMAND_NOT_ALLOWED: the role may not send it; nothing was
 * sent.  REACTOR_ROBOT_CORE_ERROR: the request failed or the model refused
 * the command; the message names the model's error code.
 */
int reactor_operator_send_command(ReactorOperator *op, const char *command, const char *data_json, char **reply_json_out, char **error_out);

/*
 * The episodes that start from the moment a stream is made, each with its
 * actions, for the host to pull.
 *
 *   - An episode is handed over when its start arrives: only the starts
 *     heard after the stream was made.
 *   - The actions of the episode running go to it, in the order they
 *     arrived.  Actions of an episode whose start the stream did not hear
 *     (one that ran when it was made) are left out; so are actions of the
 *     episode that arrive after its end.
 *   - Each episode holds up to maxsize actions not taken yet, and drops the
 *     oldest when one more arrives.
 *   - The stream holds up to maxsize episodes not taken yet.  When one more
 *     starts, the oldest episode not taken yet is discarded, with its
 *     actions.  Only the newest episode can still be running, so a discarded
 *     episode has always closed: at its end, or at the next start.  The
 *     episode running and the episodes already taken are never discarded.
 *   - An episode closes at its end, with how it ended; at the next start,
 *     with no end; or when the stream closes or the operator is destroyed,
 *     with no end.  Closing the stream detaches it.
 *
 * The stream is fed on the thread of the actions callback, from the queue
 * that hands that callback the actions and the episode callback the
 * boundaries, in the order the model sent them, whether those callbacks are
 * set or not.  Nothing waits on a clock.
 */
typedef struct ReactorOperatorEpisodes ReactorOperatorEpisodes;
typedef struct ReactorOperatorEpisode  ReactorOperatorEpisode;

/*
 * Something changed that a take on the stream, or on one of its episodes,
 * may give: an episode handed over, actions for one, an episode closed, the
 * stream closed.  Runs on the thread of the actions callback, or on the
 * thread that closes, with no lock held; must return quickly, may be called
 * with nothing new to take, and may take with a timeout of 0, never more.
 */
typedef void (*reactor_operator_episodes_ready_fn)(void *user_data);

/*
 * Start a stream of the episodes that start from now on, and store it in
 * *episodes_out; release it with reactor_operator_episodes_free(); it may
 * outlive the operator.  ready, when not NULL, is called with user_data as
 * reactor_operator_episodes_ready_fn says; it and user_data stay callable
 * until reactor_operator_episodes_free() returns 0.
 * REACTOR_ROBOT_INVALID_ARGUMENT for a NULL op or episodes_out, or a maxsize
 * of 0; *episodes_out is then untouched.
 */
int reactor_operator_episodes(
    ReactorOperator                     *op,
    size_t                               maxsize,
    reactor_operator_episodes_ready_fn   ready,
    void                                *user_data,
    ReactorOperatorEpisodes            **episodes_out,
    char                               **error_out
);

/*
 * Take the oldest episode handed over and not taken yet, waiting up to
 * timeout_ms milliseconds (negative: for as long as it takes; 0: only look).
 * On REACTOR_ROBOT_OK, stores the episode in *episode_out (release with
 * reactor_operator_episode_free()) and, when started_json_out is not NULL,
 * its start there, as reactor_operator_on_episode() hands one over (release
 * with reactor_robot_free_string()); or NULL in both once the stream closed
 * and every episode was taken: nothing more will come.
 * REACTOR_ROBOT_PENDING when the wait ended at its timeout; nothing stored.
 * With a timeout other than 0, do not call from inside a callback of this
 * library.
 */
int reactor_operator_episodes_next(
    ReactorOperatorEpisodes  *episodes,
    int64_t                   timeout_ms,
    ReactorOperatorEpisode  **episode_out,
    char                    **started_json_out,
    char                    **error_out
);

/*
 * Stop receiving episodes: the stream detaches, the episodes not taken yet
 * are dropped, and the episode running closes with no end; the actions it
 * holds can still be taken.  The ready callback is called once more, by the
 * first close only: closing a closed stream calls it no more, so a ready
 * callback may close its own stream.  Idempotent; NULL is accepted.
 */
void reactor_operator_episodes_close(ReactorOperatorEpisodes *episodes);

/*
 * Close the stream, as reactor_operator_episodes_close() does, and release
 * it.  Episodes taken from it stay valid and must still be freed.
 * 0: the ready callback is not running and will never start, so release its
 * context.  -1: it is still running (wedged, or this was called from inside
 * it); keep the context alive.  The ready callback is never called again
 * once this is called, not even from its own close, so a ready callback may
 * free its own stream; that call returns -1.  NULL returns 0.
 */
int reactor_operator_episodes_free(ReactorOperatorEpisodes *episodes);

/*
 * Take the oldest actions of the episode not taken yet, waiting up to
 * timeout_ms milliseconds (negative: for as long as it takes; 0: only look).
 * On REACTOR_ROBOT_OK, stores in *actions_out the actions, joined as the
 * actions callback hands them over, and valid until released with
 * reactor_operator_actions_free(); or NULL once the episode closed and every
 * actions it held was taken: nothing more will come.
 * REACTOR_ROBOT_PENDING when the wait ended at its timeout; nothing stored.
 * With a timeout other than 0, do not call from inside a callback of this
 * library.
 */
int reactor_operator_episode_next(
    ReactorOperatorEpisode   *episode,
    int64_t                   timeout_ms,
    ReactorOperatorActions  **actions_out,
    char                    **error_out
);

/* Release actions reactor_operator_episode_next() handed out.  NULL is
 * accepted. */
void reactor_operator_actions_free(ReactorOperatorActions *actions);

/*
 * Store in *ended_json_out how the episode ended, as
 * reactor_operator_on_episode() hands an end over (release with
 * reactor_robot_free_string()); or NULL until the model announced its end,
 * and for good when the stream or the operator closed, or the next episode
 * started, before its end was heard.
 */
int reactor_operator_episode_ended(ReactorOperatorEpisode *episode, char **ended_json_out, char **error_out);

/* Release an episode; actions taken from it stay valid until released.
 * NULL is accepted. */
void reactor_operator_episode_free(ReactorOperatorEpisode *episode);

/*
 * Leave the session and release an operator; the session goes on.  Blocks
 * while a callback in flight returns, then while the operator leaves.  Every
 * episode stream ends, its episode running closed with no end; the streams
 * and their episodes stay valid and must still be freed.
 * 0: no callback runs or will start, so release your callback context.
 * -1: a callback is still running (wedged, or this was called from inside
 * it); keep the context alive.  NULL returns 0.
 */
int reactor_operator_destroy(ReactorOperator *op);

#ifdef __cplusplus
}
#endif

#endif /* REACTOR_ROBOT_H */
