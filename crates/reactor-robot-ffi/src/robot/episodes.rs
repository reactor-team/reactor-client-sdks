//! A number of episodes in a row through the C ABI, as
//! [`Robot::run_episodes`] runs them: a host callback before each to set the
//! scene, then the episode started and run until it ends.

use std::ffi::{CStr, CString};
use std::os::raw::{c_char, c_int, c_void};
use std::sync::Arc;

use reactor_robot::{EpisodeStart, Robot, RunEpisodesError};

use reactor_ffi_support::callbacks::CallbackGate;
use reactor_ffi_support::error::{fail, Failure};
use reactor_ffi_support::runtime::runtime;

use super::{
    episode_failure, invalid, required_str, EpisodeSummaryJson, ReactorRobot, StartConfig,
    UserData, REACTOR_ROBOT_CANCELLED, REACTOR_ROBOT_NOT_CONNECTED, REACTOR_ROBOT_OK,
};

/// The callback [`reactor_robot_episodes_run`] calls before each episode,
/// with its index from 0: returns 0 to go on, or anything else to stop
/// before that episode starts, optionally storing in `*error_out` a
/// NUL-terminated message it keeps readable until it returns.
pub type ReactorRobotBeforeEachFn = unsafe extern "C" fn(
    index: usize,
    error_out: *mut *const c_char,
    user_data: *mut c_void,
) -> c_int;

/// Episodes of a robot to run in a row, from [`reactor_robot_episodes_run`].
///
/// It holds the robot on its own, so waiting on it with
/// [`reactor_episodes_run_wait`] needs no lock on the [`ReactorRobot`]
/// handle, as with [`ReactorEpisodeRun`](super::ReactorEpisodeRun).
pub struct ReactorEpisodesRun {
    robot: Arc<Robot>,
    /// The robot's gate: `before_each` runs only while it admits.
    gate: Arc<CallbackGate>,
    start: EpisodeStart,
    count: usize,
    max_steps: Option<u64>,
    before_each: Option<ReactorRobotBeforeEachFn>,
    user_data: UserData,
}

/// Why `before_each` stopped the episodes.
enum Stopped {
    /// It returned `status`, with the message it stored, if any.
    Returned {
        status: c_int,
        message: Option<String>,
    },
    /// The robot was destroyed, so it was not called.
    Destroyed,
}

/// Prepare to run `count` episodes of `robot` in a row, each started with
/// `start_json` and run for at most `max_steps` steps when it is 0 or more,
/// or with no limit of the robot's own when it is negative, and store the
/// run in `*run_out`. Nothing is sent until [`reactor_episodes_run_wait`].
///
/// `start_json` is null, for episodes with nothing asked of them, or a JSON
/// object as [`reactor_robot_start_episode`](super::reactor_robot_start_episode)
/// reads it. `before_each`, when not null, is called with `user_data` and the
/// index of each episode, from 0, before it starts, to set the scene: on the
/// thread that waits, so the episode starts once it returns, and outside any
/// lock or task of this library, so it may call this library's blocking
/// functions on the robot. It returns 0 to go on; anything else stops the
/// run before that episode starts ([`ReactorRobotBeforeEachFn`]). It runs
/// only while the robot's callbacks may, as the actions callback does: never
/// once [`reactor_robot_destroy`](super::reactor_robot_destroy) began, which
/// waits for one in flight.
///
/// Release the run with [`reactor_episodes_run_free`]; it may outlive the
/// robot.
///
/// # Errors
///
/// `REACTOR_ROBOT_INVALID_ARGUMENT` for a null `robot` or `run_out`, or a
/// `start_json` that does not parse; `*run_out` is then untouched.
///
/// # Safety
///
/// `robot` must be null or a live robot. `start_json` must be null or a
/// NUL-terminated string. `run_out` and `error_out` must be null or
/// writable. `before_each` and `user_data` must stay callable until
/// [`reactor_episodes_run_wait`] returns.
#[no_mangle]
pub unsafe extern "C" fn reactor_robot_episodes_run(
    robot: *mut ReactorRobot,
    start_json: *const c_char,
    count: usize,
    max_steps: i64,
    before_each: Option<ReactorRobotBeforeEachFn>,
    user_data: *mut c_void,
    run_out: *mut *mut ReactorEpisodesRun,
    error_out: *mut *mut c_char,
) -> c_int {
    let result = (|| {
        let robot = robot.as_ref().ok_or_else(|| invalid("robot is null"))?;
        if run_out.is_null() {
            return Err(invalid("run_out is null"));
        }
        let start = if start_json.is_null() {
            EpisodeStart::default()
        } else {
            StartConfig::parse(required_str(start_json, "start_json")?).map_err(invalid)?
        };
        *run_out = Box::into_raw(Box::new(ReactorEpisodesRun {
            robot: Arc::clone(&robot.robot),
            gate: Arc::clone(&robot.gate),
            start,
            count,
            max_steps: u64::try_from(max_steps).ok(),
            before_each,
            user_data: UserData(user_data as usize),
        }));
        Ok(())
    })();
    match result {
        Ok(()) => REACTOR_ROBOT_OK,
        Err(failure) => fail(error_out, failure),
    }
}

/// Calls `before_each` for episode `index`, while `gate` admits.
unsafe fn call_before_each(
    gate: &CallbackGate,
    before_each: ReactorRobotBeforeEachFn,
    user_data: UserData,
    index: usize,
) -> Result<(), Stopped> {
    let Some(_admitted) = gate.enter() else {
        return Err(Stopped::Destroyed);
    };
    let mut message: *const c_char = std::ptr::null();
    let status = before_each(index, &mut message, user_data.0 as *mut c_void);
    if status == 0 {
        return Ok(());
    }
    let message = (!message.is_null())
        .then(|| CStr::from_ptr(message).to_string_lossy().into_owned())
        .filter(|m| !m.is_empty());
    Err(Stopped::Returned { status, message })
}

fn run_failure(error: RunEpisodesError<Stopped>) -> Failure {
    match error {
        RunEpisodesError::BeforeEach {
            index,
            error: Stopped::Returned { status, message },
        } => (
            REACTOR_ROBOT_CANCELLED,
            match message {
                Some(message) => format!("before_each({index}) stopped the run: {message}"),
                None => format!("before_each({index}) stopped the run: it returned {status}"),
            },
        ),
        RunEpisodesError::BeforeEach {
            index,
            error: Stopped::Destroyed,
        } => (
            REACTOR_ROBOT_NOT_CONNECTED,
            format!("the robot was destroyed before episode {index} of the run"),
        ),
        RunEpisodesError::Episode(error) => episode_failure(error),
    }
}

/// Run the episodes of `run` in a row, and store how each turned out in
/// `*results_json_out`, a JSON array the caller releases with
/// [`reactor_robot_free_string`](crate::reactor_robot_free_string): one
/// object per episode, in order, as
/// [`reactor_episode_run_wait`](super::reactor_episode_run_wait) reports one.
///
/// Before each episode, `before_each` is called with its index; the episode
/// starts once it returns, and runs as `reactor_episode_run_wait` runs it.
/// The first error stops the run: the episodes after it are not run, and one
/// whose `before_each` stopped the run is never started.
///
/// # Errors
///
/// `REACTOR_ROBOT_CANCELLED` when `before_each` returned anything but 0; the
/// message names the episode, and holds the one `before_each` stored, if any.
/// `REACTOR_ROBOT_NOT_CONNECTED` when the robot was destroyed before an
/// episode's `before_each`. Otherwise the errors of
/// [`reactor_robot_start_episode`](super::reactor_robot_start_episode) and
/// `reactor_episode_run_wait`. `REACTOR_ROBOT_INVALID_ARGUMENT` for a null
/// `run` or `results_json_out`. `*results_json_out` is untouched on error.
///
/// # Safety
///
/// `run` must be null or a live run, not waited on by another thread.
/// `results_json_out` and `error_out` must be null or writable. Must not be
/// called from a thread of this library's async runtime, nor from inside a
/// callback of this library.
#[no_mangle]
pub unsafe extern "C" fn reactor_episodes_run_wait(
    run: *mut ReactorEpisodesRun,
    results_json_out: *mut *mut c_char,
    error_out: *mut *mut c_char,
) -> c_int {
    let result = (|| {
        let run = run.as_ref().ok_or_else(|| invalid("run is null"))?;
        if results_json_out.is_null() {
            return Err(invalid("results_json_out is null"));
        }
        let before_each = |index: usize| -> Result<(), Stopped> {
            let Some(callback) = run.before_each else {
                return Ok(());
            };
            // Out of the runtime: the host's callback may block on this
            // library's own calls, which run their futures to completion.
            tokio::task::block_in_place(|| {
                // SAFETY: the host vouched for the callback and its
                // user_data until this wait returns.
                unsafe { call_before_each(&run.gate, callback, run.user_data, index) }
            })
        };
        let results = runtime()
            .block_on(
                run.robot
                    .run_episodes(&run.start, run.count, before_each, run.max_steps),
            )
            .map_err(run_failure)?;
        let results: Vec<EpisodeSummaryJson<'_>> =
            results.iter().map(EpisodeSummaryJson::of).collect();
        let json = serde_json::to_string(&results).expect("episode results serialize");
        *results_json_out = CString::new(json).expect("JSON has no NUL").into_raw();
        Ok(())
    })();
    match result {
        Ok(()) => REACTOR_ROBOT_OK,
        Err(failure) => fail(error_out, failure),
    }
}

/// Release a run. Null is accepted.
///
/// # Safety
///
/// `run` must be null or a live run, not in use on another thread, and must
/// not be used again.
#[no_mangle]
pub unsafe extern "C" fn reactor_episodes_run_free(run: *mut ReactorEpisodesRun) {
    if !run.is_null() {
        drop(Box::from_raw(run));
    }
}
