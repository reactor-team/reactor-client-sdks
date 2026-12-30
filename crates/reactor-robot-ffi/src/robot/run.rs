//! The robot's run through the C ABI: the readers that feed its loop, the
//! fields set on it, the loop started and stopped, its stats, and the waits
//! on a run and on a set.

use std::ffi::{CStr, CString};
use std::os::raw::{c_char, c_int, c_void};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use reactor_robot::{
    CameraFrame, CancelToken, FutureError, ReaderId, RunError, RunHandle, RunStats, SetError,
};

use reactor_ffi_support::callbacks::CallbackGate;
use reactor_ffi_support::error::{fail, Failure};
use reactor_ffi_support::runtime::runtime;

use super::{
    invalid, required_str, ReactorRobot, UserData, REACTOR_PIXEL_FORMAT_RGB8,
    REACTOR_ROBOT_CANCELLED, REACTOR_ROBOT_CORE_ERROR, REACTOR_ROBOT_INVALID_ARGUMENT,
    REACTOR_ROBOT_NOT_CONNECTED, REACTOR_ROBOT_OK, REACTOR_ROBOT_PENDING,
    REACTOR_ROBOT_UNKNOWN_CAMERA,
};

/// Whether the newest run started through the C ABI has ended: its loop
/// left its last tick, as opposed to only being asked to stop.
#[derive(Default)]
pub(super) struct RunExit {
    /// The runs started so far, and whether the newest has ended.
    state: Mutex<(u64, bool)>,
    ended: Condvar,
}

impl RunExit {
    /// Follows `run`, started now, until its loop ends.
    fn follow(self: &Arc<Self>, run: RunHandle) {
        let generation = {
            let mut state = self.state.lock().unwrap();
            *state = (state.0 + 1, false);
            state.0
        };
        let exit = Arc::clone(self);
        thread::Builder::new()
            .name("reactor-robot-run-wait".into())
            .spawn(move || {
                // The only wait on the run: it returns once the loop's
                // thread, and with it its last tick, is done.
                run.wait();
                let mut state = exit.state.lock().unwrap();
                if state.0 == generation {
                    state.1 = true;
                    exit.ended.notify_all();
                }
            })
            .expect("spawn the thread that waits for a robot's run");
    }

    /// Whether a run was started here, and then whether it has ended.
    fn ended(&self) -> Option<bool> {
        let (runs, ended) = *self.state.lock().unwrap();
        (runs > 0).then_some(ended)
    }

    /// Waits until the newest run ended, for at most `timeout`; whether it
    /// did. True when none was started.
    fn wait(&self, timeout: Option<Duration>) -> bool {
        let deadline = timeout.map(|t| Instant::now() + t);
        let mut state = self.state.lock().unwrap();
        while state.0 > 0 && !state.1 {
            match deadline {
                None => state = self.ended.wait(state).unwrap(),
                Some(deadline) => {
                    let now = Instant::now();
                    if now >= deadline {
                        return false;
                    }
                    state = self.ended.wait_timeout(state, deadline - now).unwrap().0;
                }
            }
        }
        true
    }
}

fn set_failure(error: SetError) -> Failure {
    use reactor_robot::CommandError;
    let status = match error {
        SetError::EmptyName => REACTOR_ROBOT_INVALID_ARGUMENT,
        SetError::Command {
            source: CommandError::NotConnected,
            ..
        } => REACTOR_ROBOT_NOT_CONNECTED,
        SetError::Future(FutureError::Cancelled) => REACTOR_ROBOT_CANCELLED,
        SetError::Future(FutureError::TimedOut(_)) => REACTOR_ROBOT_PENDING,
        _ => REACTOR_ROBOT_CORE_ERROR,
    };
    (status, error.to_string())
}

fn run_failure(error: RunError) -> Failure {
    let status = match error {
        RunError::NotConnected => REACTOR_ROBOT_NOT_CONNECTED,
        RunError::UnknownCamera { .. } => REACTOR_ROBOT_UNKNOWN_CAMERA,
        _ => REACTOR_ROBOT_INVALID_ARGUMENT,
    };
    (status, error.to_string())
}

/// A camera frame a reader hands back, filled by the reader set with
/// [`reactor_robot_camera`].
///
/// `data` stays the reader's own: the SDK copies it as soon as the reader
/// returns, and the reader must keep it readable until then.
#[repr(C)]
pub struct ReactorRobotFrame {
    /// The pixel layout of `data`; only `REACTOR_PIXEL_FORMAT_RGB8` for now.
    pub format: u32,
    /// Width in pixels.
    pub width: u32,
    /// Height in pixels.
    pub height: u32,
    /// The pixels: `width * height * 3` bytes in RGB8.
    pub data: *const u8,
    /// Bytes at `data`.
    pub len: usize,
}

/// A camera's reader: fills `*frame_out` with the camera's newest frame and
/// returns 1, returns 0 when it has none this tick, or a negative value when
/// the read failed.
pub type ReactorRobotReadFrameFn =
    unsafe extern "C" fn(frame_out: *mut ReactorRobotFrame, user_data: *mut c_void) -> c_int;

/// The state's reader: stores the robot's state, a NUL-terminated JSON
/// object it keeps readable until it returns, in `*state_json_out` and
/// returns 1, returns 0 when it has none this tick, or a negative value when
/// the read failed.
pub type ReactorRobotReadStateFn =
    unsafe extern "C" fn(state_json_out: *mut *const c_char, user_data: *mut c_void) -> c_int;

/// Reads one frame from `callback`, copying it, while `gate` admits.
unsafe fn read_frame(
    gate: &CallbackGate,
    callback: ReactorRobotReadFrameFn,
    user_data: UserData,
) -> Result<Option<CameraFrame>, String> {
    let Some(_admitted) = gate.enter() else {
        return Ok(None);
    };
    let mut frame = ReactorRobotFrame {
        format: REACTOR_PIXEL_FORMAT_RGB8,
        width: 0,
        height: 0,
        data: std::ptr::null(),
        len: 0,
    };
    let status = callback(&mut frame, user_data.0 as *mut c_void);
    match status {
        0 => return Ok(None),
        1 => {}
        status if status < 0 => return Err(format!("the reader returned {status}")),
        status => return Err(format!("the reader returned {status}, not 1, 0 or below")),
    }
    if frame.format != REACTOR_PIXEL_FORMAT_RGB8 {
        return Err(format!(
            "the reader's frame has unknown pixel format {}",
            frame.format
        ));
    }
    if frame.data.is_null() {
        return Err("the reader's frame has no data".into());
    }
    let data = std::slice::from_raw_parts(frame.data, frame.len).to_vec();
    Ok(Some(CameraFrame::rgb8(frame.width, frame.height, data)))
}

/// Reads the state from `callback`, parsing it, while `gate` admits.
unsafe fn read_state(
    gate: &CallbackGate,
    callback: ReactorRobotReadStateFn,
    user_data: UserData,
) -> Result<Option<serde_json::Value>, String> {
    let Some(_admitted) = gate.enter() else {
        return Ok(None);
    };
    let mut json: *const c_char = std::ptr::null();
    let status = callback(&mut json, user_data.0 as *mut c_void);
    match status {
        0 => return Ok(None),
        1 => {}
        status if status < 0 => return Err(format!("the reader returned {status}")),
        status => return Err(format!("the reader returned {status}, not 1, 0 or below")),
    }
    if json.is_null() {
        return Err("the reader returned no state".into());
    }
    let raw = CStr::from_ptr(json)
        .to_str()
        .map_err(|_| "the reader's state is not UTF-8".to_string())?;
    serde_json::from_str(raw)
        .map(Some)
        .map_err(|e| format!("the reader's state is not JSON: {e}"))
}

/// Read camera `name` with `callback` at each tick of
/// [`reactor_robot_start`], replacing the reader it had.
///
/// The reader runs on a thread of the SDK of its own, never the caller's,
/// one read at a time, and must return within half a period or its frame is
/// left out of that tick. The frame it hands back is copied as soon as it
/// returns. A frame the capture refuses (empty, or a buffer of the wrong
/// size) is logged and left out; a read that returns a negative value is
/// counted as failed. A run already started keeps the readers it started
/// with.
///
/// Every reader set, and its `user_data`, stays callable until
/// [`reactor_robot_destroy`](super::reactor_robot_destroy) returns 0, as the actions callback does.
///
/// # Errors
///
/// `REACTOR_ROBOT_INVALID_ARGUMENT` for a null `robot`, `name` or
/// `callback`. A camera the robot does not publish is refused by
/// [`reactor_robot_start`].
///
/// # Safety
///
/// `robot` must be null or a live robot. `name` must be null or a
/// NUL-terminated string. `user_data` must be safe to use from the SDK's
/// threads. `error_out` must be null or writable.
#[no_mangle]
pub unsafe extern "C" fn reactor_robot_camera(
    robot: *mut ReactorRobot,
    name: *const c_char,
    callback: Option<ReactorRobotReadFrameFn>,
    user_data: *mut c_void,
    error_out: *mut *mut c_char,
) -> c_int {
    let result = (|| {
        let robot = robot.as_ref().ok_or_else(|| invalid("robot is null"))?;
        let name = required_str(name, "name")?;
        let callback = callback.ok_or_else(|| invalid("callback is null"))?;
        let gate = Arc::clone(&robot.gate);
        let user_data = UserData(user_data as usize);
        robot.robot.try_camera(name, move || {
            // SAFETY: the host vouched for the callback and its user_data
            // until destroy, which the gate keeps.
            unsafe { read_frame(&gate, callback, user_data) }
        });
        Ok(())
    })();
    match result {
        Ok(()) => REACTOR_ROBOT_OK,
        Err(failure) => fail(error_out, failure),
    }
}

/// Read the robot's state with `callback` at each tick of
/// [`reactor_robot_start`], replacing the reader it had.
///
/// Runs as a camera's reader does ([`reactor_robot_camera`]); the JSON it
/// hands back is parsed as soon as it returns, and must be an object.
///
/// # Errors
///
/// `REACTOR_ROBOT_INVALID_ARGUMENT` for a null `robot` or `callback`.
///
/// # Safety
///
/// As [`reactor_robot_camera`].
#[no_mangle]
pub unsafe extern "C" fn reactor_robot_state(
    robot: *mut ReactorRobot,
    callback: Option<ReactorRobotReadStateFn>,
    user_data: *mut c_void,
    error_out: *mut *mut c_char,
) -> c_int {
    let result = (|| {
        let robot = robot.as_ref().ok_or_else(|| invalid("robot is null"))?;
        let callback = callback.ok_or_else(|| invalid("callback is null"))?;
        let gate = Arc::clone(&robot.gate);
        let user_data = UserData(user_data as usize);
        robot.robot.try_state(move || {
            // SAFETY: as in reactor_robot_camera.
            unsafe { read_state(&gate, callback, user_data) }
        });
        Ok(())
    })();
    match result {
        Ok(()) => REACTOR_ROBOT_OK,
        Err(failure) => fail(error_out, failure),
    }
}

/// Set fields of the model, `fields_json` a JSON object of each field and its
/// value: each goes as its `set_<field>` command, with `{<field>: value}`.
///
/// The fields are recorded, each replacing the value it had, and sent again
/// at every connect. They are sent now, in order, and this blocks until the
/// model took them.
///
/// # Errors
///
/// `REACTOR_ROBOT_INVALID_ARGUMENT` for a null `robot`, JSON that does not
/// parse or is not an object, or a field with no name; nothing is recorded.
/// `REACTOR_ROBOT_NOT_CONNECTED` once the robot is no longer connected.
/// `REACTOR_ROBOT_CORE_ERROR` for a field the robot's role may not set, as
/// one the model does not have, or that the model refused; the fields after
/// it are not sent, and all stay recorded.
///
/// # Safety
///
/// `robot` must be null or a live robot. `fields_json` must be null or a
/// NUL-terminated string. `error_out` must be null or writable. Must not be
/// called from a thread of this library's async runtime, nor from inside a
/// callback of this library.
#[no_mangle]
pub unsafe extern "C" fn reactor_robot_set(
    robot: *mut ReactorRobot,
    fields_json: *const c_char,
    error_out: *mut *mut c_char,
) -> c_int {
    let result = (|| {
        let robot = robot.as_ref().ok_or_else(|| invalid("robot is null"))?;
        let fields = parse_fields(fields_json)?;
        runtime()
            .block_on(robot.robot.set(fields))
            .map_err(set_failure)
    })();
    match result {
        Ok(()) => REACTOR_ROBOT_OK,
        Err(failure) => fail(error_out, failure),
    }
}

/// The fields a set reads from `fields_json`: a JSON object.
unsafe fn parse_fields(
    fields_json: *const c_char,
) -> Result<serde_json::Map<String, serde_json::Value>, Failure> {
    let raw = required_str(fields_json, "fields_json")?;
    let fields: serde_json::Value =
        serde_json::from_str(raw).map_err(|e| invalid(format!("fields are not JSON: {e}")))?;
    match fields {
        serde_json::Value::Object(fields) => Ok(fields),
        _ => Err(invalid("fields must be a JSON object")),
    }
}

/// Start the robot's loop on a thread of the SDK, and return at once.
///
/// At `hz` ticks a second, or at the rate the model's session states when
/// `hz` is 0, each tick stamps one capture, reads every camera and the state
/// into it in parallel with the readers set with [`reactor_robot_camera`] and
/// [`reactor_robot_state`], each within half a period, and sends it as
/// [`reactor_robot_send`](super::reactor_robot_send) does. The ticks never drift: a late one never
/// pushes the next, and those the loop fell a whole period behind on are
/// skipped. The actions reach the callback set with
/// [`reactor_robot_on_actions`](super::reactor_robot_on_actions).
///
/// The run lasts until [`reactor_robot_stop`] or
/// [`reactor_robot_destroy`](super::reactor_robot_destroy);
/// [`reactor_robot_run_stats`] tells whether it still runs, and
/// [`reactor_robot_run_wait`] waits until it ended.
///
/// # Errors
///
/// `REACTOR_ROBOT_INVALID_ARGUMENT` for a null `robot`, an `hz` below zero or
/// not a number, an `hz` of 0 for a model that states no rate, no reader at
/// all, or a run already running. `REACTOR_ROBOT_NOT_CONNECTED` once the
/// robot is no longer connected. `REACTOR_ROBOT_UNKNOWN_CAMERA` for a reader
/// of a camera the robot did not publish.
///
/// # Safety
///
/// `robot` must be null or a live robot. `error_out` must be null or
/// writable.
#[no_mangle]
pub unsafe extern "C" fn reactor_robot_start(
    robot: *mut ReactorRobot,
    hz: f64,
    error_out: *mut *mut c_char,
) -> c_int {
    let result = (|| {
        let robot = robot.as_ref().ok_or_else(|| invalid("robot is null"))?;
        let hz = (hz != 0.0).then_some(hz);
        let run = robot.robot.start(hz).map_err(run_failure)?;
        robot.run_exit.follow(run);
        Ok(())
    })();
    match result {
        Ok(()) => REACTOR_ROBOT_OK,
        Err(failure) => fail(error_out, failure),
    }
}

/// Stop the robot's loop, if it runs, without waiting: no tick fires after
/// the one in flight. Stopping a loop that is not running does nothing.
///
/// It stops the captures, not the robot: the chunks received or on their way
/// still play until [`reactor_robot_halt`](super::reactor_robot_halt).
///
/// # Errors
///
/// `REACTOR_ROBOT_INVALID_ARGUMENT` for a null `robot`.
///
/// # Safety
///
/// `robot` must be null or a live robot.
#[no_mangle]
pub unsafe extern "C" fn reactor_robot_stop(robot: *mut ReactorRobot) -> c_int {
    let Some(robot) = robot.as_ref() else {
        return REACTOR_ROBOT_INVALID_ARGUMENT;
    };
    robot.robot.stop();
    REACTOR_ROBOT_OK
}

/// What a run did, as [`reactor_robot_run_stats`] reports it.
fn run_stats_json(stats: &RunStats, running: bool) -> serde_json::Value {
    let readers: Vec<serde_json::Value> = stats
        .readers
        .iter()
        .map(|r| {
            let (kind, name) = match &r.reader {
                ReaderId::Camera(camera) => ("camera", Some(camera.as_str())),
                ReaderId::State => ("state", None),
            };
            serde_json::json!({
                "kind": kind, "name": name, "read": r.read, "empty": r.empty,
                "late": r.late, "busy": r.busy, "failed": r.failed,
            })
        })
        .collect();
    serde_json::json!({
        "running": running,
        "hz": stats.hz,
        "ticks": stats.ticks,
        "missed_ticks": stats.missed_ticks,
        "sent": stats.sent,
        "send_errors": stats.send_errors,
        "empty_ticks": stats.empty_ticks,
        "readers": readers,
    })
}

/// Store what the robot's newest loop did in `*stats_json_out`, a JSON
/// object the caller releases with
/// [`reactor_robot_free_string`](crate::reactor_robot_free_string), or the JSON `null`
/// before the robot ever ran: `running` (whether its loop has yet to leave
/// its last tick: a run asked to stop runs until it has), `hz`,
/// `ticks`, `missed_ticks` (skipped as the loop fell behind), `sent`,
/// `send_errors`, `empty_ticks` (nothing to send), and `readers`, cameras
/// first, then the state, each with `kind` (`"camera"` or `"state"`), `name`
/// (the camera, or null), `read`, `empty`, `late` (not back within half a
/// period), `busy` (still reading when a tick fired) and `failed`.
///
/// # Errors
///
/// `REACTOR_ROBOT_INVALID_ARGUMENT` for a null `robot` or `stats_json_out`;
/// `*stats_json_out` is then untouched.
///
/// # Safety
///
/// `robot` must be null or a live robot. `stats_json_out` and `error_out`
/// must be null or writable.
#[no_mangle]
pub unsafe extern "C" fn reactor_robot_run_stats(
    robot: *mut ReactorRobot,
    stats_json_out: *mut *mut c_char,
    error_out: *mut *mut c_char,
) -> c_int {
    let result = (|| {
        let robot = robot.as_ref().ok_or_else(|| invalid("robot is null"))?;
        if stats_json_out.is_null() {
            return Err(invalid("stats_json_out is null"));
        }
        let json = match robot.robot.last_run() {
            // Running until the loop left its last tick, not only until it
            // was asked to stop: its counters are final only then.
            Some(run) => {
                let ended = robot.run_exit.ended().unwrap_or_else(|| run.stopped());
                run_stats_json(&run.stats(), !ended)
            }
            None => serde_json::Value::Null,
        };
        *stats_json_out = CString::new(json.to_string())
            .expect("JSON has no NUL")
            .into_raw();
        Ok(())
    })();
    match result {
        Ok(()) => REACTOR_ROBOT_OK,
        Err(failure) => fail(error_out, failure),
    }
}

/// Wait until the robot's newest run ended, for at most `timeout_ms`
/// milliseconds (negative: for as long as it takes; 0: only look): until its
/// loop left its last tick, which [`reactor_robot_stop`] does not wait for.
/// Its statistics are final from then on. A robot that never ran has
/// nothing to wait for.
///
/// # Errors
///
/// `REACTOR_ROBOT_PENDING` when the run still runs at the timeout.
/// `REACTOR_ROBOT_INVALID_ARGUMENT` for a null `robot`.
///
/// # Safety
///
/// `robot` must be null or a live robot. `error_out` must be null or
/// writable. Must not be called from inside a callback of this library.
#[no_mangle]
pub unsafe extern "C" fn reactor_robot_run_wait(
    robot: *mut ReactorRobot,
    timeout_ms: i64,
    error_out: *mut *mut c_char,
) -> c_int {
    let Some(robot) = robot.as_ref() else {
        return fail(error_out, invalid("robot is null"));
    };
    let timeout = u64::try_from(timeout_ms).ok().map(Duration::from_millis);
    if robot.run_exit.wait(timeout) {
        REACTOR_ROBOT_OK
    } else {
        fail(
            error_out,
            (REACTOR_ROBOT_PENDING, "the run is still running".into()),
        )
    }
}

/// A set of the model's fields on its way, begun with
/// [`reactor_robot_set_begin`]: to wait for, cancel and release.
pub struct ReactorRobotSet {
    cancel: CancelToken,
    shared: Arc<SetShared>,
}

struct SetShared {
    outcome: Mutex<Option<Result<(), Failure>>>,
    done: Condvar,
}

/// Begin setting fields of the model, as [`reactor_robot_set`] does, and
/// return at once with the set on its way in `*set_out`, to wait for with
/// [`reactor_robot_set_wait`], cancel with [`reactor_robot_set_cancel`], and
/// release with [`reactor_robot_set_free`].
///
/// The fields are recorded, and the set takes its turn, before this
/// returns: sets reach the model in the order they were begun, after the
/// fields a connect sends.
///
/// # Errors
///
/// `REACTOR_ROBOT_INVALID_ARGUMENT` for a null `robot` or `set_out`, or
/// JSON that is not an object; nothing is recorded and `*set_out` is
/// untouched. Every other failure is the set's own, returned by
/// [`reactor_robot_set_wait`].
///
/// # Safety
///
/// `robot` must be null or a live robot. `fields_json` must be null or a
/// NUL-terminated string. `set_out` and `error_out` must be null or
/// writable.
#[no_mangle]
pub unsafe extern "C" fn reactor_robot_set_begin(
    robot: *mut ReactorRobot,
    fields_json: *const c_char,
    set_out: *mut *mut ReactorRobotSet,
    error_out: *mut *mut c_char,
) -> c_int {
    let result = (|| {
        let robot = robot.as_ref().ok_or_else(|| invalid("robot is null"))?;
        if set_out.is_null() {
            return Err(invalid("set_out is null"));
        }
        let fields = parse_fields(fields_json)?;
        let future = robot.robot.set(fields);
        let cancel = future.cancel_token();
        let shared = Arc::new(SetShared {
            outcome: Mutex::new(None),
            done: Condvar::new(),
        });
        let done = Arc::clone(&shared);
        runtime().spawn(async move {
            let outcome = future.await.map_err(set_failure);
            *done.outcome.lock().unwrap() = Some(outcome);
            done.done.notify_all();
        });
        *set_out = Box::into_raw(Box::new(ReactorRobotSet { cancel, shared }));
        Ok(())
    })();
    match result {
        Ok(()) => REACTOR_ROBOT_OK,
        Err(failure) => fail(error_out, failure),
    }
}

/// Wait for `set` for at most `timeout_ms` milliseconds (negative: for as
/// long as it takes; 0: only look). Every later wait returns the same.
///
/// # Errors
///
/// `REACTOR_ROBOT_PENDING` when the set is still on its way at the timeout;
/// it goes on. `REACTOR_ROBOT_CANCELLED` once it was cancelled.
/// `REACTOR_ROBOT_INVALID_ARGUMENT` for a null `set`. Otherwise as
/// [`reactor_robot_set`].
///
/// # Safety
///
/// `set` must be null or a live set. `error_out` must be null or writable.
/// Must not be called from a thread of this library's async runtime, nor
/// from inside a callback of this library.
#[no_mangle]
pub unsafe extern "C" fn reactor_robot_set_wait(
    set: *mut ReactorRobotSet,
    timeout_ms: i64,
    error_out: *mut *mut c_char,
) -> c_int {
    let Some(set) = set.as_ref() else {
        return fail(error_out, invalid("set is null"));
    };
    let deadline = u64::try_from(timeout_ms)
        .ok()
        .map(|ms| Instant::now() + Duration::from_millis(ms));
    let mut outcome = set.shared.outcome.lock().unwrap();
    while outcome.is_none() {
        match deadline {
            None => outcome = set.shared.done.wait(outcome).unwrap(),
            Some(deadline) => {
                let now = Instant::now();
                if now >= deadline {
                    return fail(
                        error_out,
                        (REACTOR_ROBOT_PENDING, "the set is still on its way".into()),
                    );
                }
                outcome = set
                    .shared
                    .done
                    .wait_timeout(outcome, deadline - now)
                    .unwrap()
                    .0;
            }
        }
    }
    match outcome.as_ref().expect("waited above") {
        Ok(()) => REACTOR_ROBOT_OK,
        Err(failure) => fail(error_out, failure.clone()),
    }
}

/// Cancel `set`: it stops waiting for the model at once, and sends none of
/// its fields after the one on its way, which is not rolled back; its wait
/// then returns `REACTOR_ROBOT_CANCELLED`. The fields stay recorded for the
/// next connect. A set that already ended keeps its outcome. Null is
/// accepted.
///
/// # Safety
///
/// `set` must be null or a live set.
#[no_mangle]
pub unsafe extern "C" fn reactor_robot_set_cancel(set: *mut ReactorRobotSet) {
    if let Some(set) = set.as_ref() {
        set.cancel.cancel();
    }
}

/// Release `set`, cancelling it if it is still on its way. Null is accepted.
///
/// # Safety
///
/// `set` must be null or a live set, not waited on by another thread, and
/// must not be used again.
#[no_mangle]
pub unsafe extern "C" fn reactor_robot_set_free(set: *mut ReactorRobotSet) {
    if !set.is_null() {
        let set = Box::from_raw(set);
        set.cancel.cancel();
    }
}
