//! A number of episodes in a row through the C ABI, as
//! [`Robot::run_episodes`] runs them: a host callback before each to set the
//! scene, then the episode started and run until it ends.

use std::ffi::{CStr, CString};
use std::os::raw::{c_char, c_int, c_void};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures::future::BoxFuture;
use reactor_robot::{
    CancelToken, EpisodeStart, EpisodeSummary, Robot, RunEpisodesError, RunEpisodesStopped,
};

use reactor_ffi_support::callbacks::CallbackGate;
use reactor_ffi_support::error::{fail, Failure};
use reactor_ffi_support::runtime::runtime;

use super::{
    episode_failure, invalid, required_str, EpisodeSummaryJson, ReactorRobot, StartConfig,
    UserData, REACTOR_ROBOT_CANCELLED, REACTOR_ROBOT_NOT_CONNECTED, REACTOR_ROBOT_OK,
    REACTOR_ROBOT_PENDING,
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

/// What [`Robot::run_episodes`] returns, with `before_each` stopped as the
/// host's callback says.
type Outcome = Result<Vec<EpisodeSummary>, RunEpisodesStopped<Stopped>>;

/// Episodes of a robot to run in a row, from [`reactor_robot_episodes_run`].
///
/// It holds the robot on its own, so waiting on it with
/// [`reactor_episodes_run_wait`] needs no lock on the [`ReactorRobot`]
/// handle, as with [`ReactorEpisodeRun`](super::ReactorEpisodeRun).
pub struct ReactorEpisodesRun {
    /// The run, made by the first wait and driven by each wait in turn, on
    /// the thread that waits.
    work: Mutex<Work>,
    /// Cancels the run, from any thread.
    cancel: CancelToken,
}

enum Work {
    /// Not waited on yet.
    Ready(Box<Prepared>),
    /// Waited on, not finished.
    Running(BoxFuture<'static, Outcome>),
    /// Finished, and its outcome handed out.
    Done,
}

/// What a run needs before it starts.
struct Prepared {
    robot: Arc<Robot>,
    /// The robot's gate: `before_each` runs only while it admits.
    gate: Arc<CallbackGate>,
    start: EpisodeStart,
    count: usize,
    max_steps: Option<u64>,
    before_each: Option<ReactorRobotBeforeEachFn>,
    user_data: UserData,
}

impl Prepared {
    /// The run, as one future that calls `before_each` on the thread that
    /// polls it.
    fn into_work(self, cancel: CancelToken) -> BoxFuture<'static, Outcome> {
        let Prepared {
            robot,
            gate,
            start,
            count,
            max_steps,
            before_each,
            user_data,
        } = self;
        Box::pin(async move {
            let before_each = |index: usize| -> Result<(), Stopped> {
                let Some(callback) = before_each else {
                    return Ok(());
                };
                // Out of the runtime: the host's callback may block on this
                // library's own calls, which run their futures to completion.
                tokio::task::block_in_place(|| {
                    // SAFETY: the host vouched for the callback and its
                    // user_data until the run's last wait returns; the run
                    // calls it only from a wait, never once cancelled.
                    unsafe { call_before_each(&gate, callback, user_data, index) }
                })
            };
            robot
                .run_episodes(&start, count, before_each, max_steps, &cancel)
                .await
        })
    }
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
/// writable. `before_each` and `user_data` must stay callable until the
/// run's last [`reactor_episodes_run_wait`] returns, or
/// [`reactor_episodes_run_free`].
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
        let prepared = Prepared {
            robot: Arc::clone(&robot.robot),
            gate: Arc::clone(&robot.gate),
            start,
            count,
            max_steps: u64::try_from(max_steps).ok(),
            before_each,
            user_data: UserData(user_data as usize),
        };
        *run_out = Box::into_raw(Box::new(ReactorEpisodesRun {
            work: Mutex::new(Work::Ready(Box::new(prepared))),
            cancel: CancelToken::new(),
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
        RunEpisodesError::Cancelled => (
            REACTOR_ROBOT_CANCELLED,
            "the run of episodes was cancelled".into(),
        ),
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

/// Run the episodes of `run` in a row, for at most `timeout_ms`
/// milliseconds (negative: for as long as it takes; 0: only look), and store
/// how each that finished turned out in `*results_json_out`, a JSON array the
/// caller releases with
/// [`reactor_robot_free_string`](crate::reactor_robot_free_string): one
/// object per episode, in order, as
/// [`reactor_episode_run_wait`](super::reactor_episode_run_wait) reports one.
///
/// Before each episode, `before_each` is called with its index, on the thread
/// that waits; the episode starts once it returns, and runs as
/// `reactor_episode_run_wait` runs it. The first error stops the run: the
/// episodes after it are not run, and one whose `before_each` stopped the run
/// is never started. [`reactor_episodes_run_cancel`] stops it too. However
/// the run stops early, it attempts to end the episode in progress as aborted.
/// If ending it fails, the original run error is preserved and the episode may
/// remain running.
///
/// A wait that times out returns `REACTOR_ROBOT_PENDING` and the run goes on
/// with the next wait: the run moves on only while a thread waits on it.
///
/// # Errors
///
/// `REACTOR_ROBOT_PENDING` at the timeout; `*results_json_out` is untouched.
/// `REACTOR_ROBOT_CANCELLED` when `before_each` returned anything but 0 (the
/// message names the episode, and holds the one `before_each` stored, if
/// any), or when the run was cancelled.
/// `REACTOR_ROBOT_NOT_CONNECTED` when the robot was destroyed before an
/// episode's `before_each`. Otherwise the errors of
/// [`reactor_robot_start_episode`](super::reactor_robot_start_episode) and
/// `reactor_episode_run_wait`. On all of these, `*results_json_out` holds the
/// episodes that finished before the run stopped, perhaps none.
/// `REACTOR_ROBOT_INVALID_ARGUMENT` for a null `run` or `results_json_out`,
/// or a run already waited on to its end; `*results_json_out` is untouched.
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
    timeout_ms: i64,
    results_json_out: *mut *mut c_char,
    error_out: *mut *mut c_char,
) -> c_int {
    let result = (|| {
        let run = run.as_ref().ok_or_else(|| invalid("run is null"))?;
        if results_json_out.is_null() {
            return Err(invalid("results_json_out is null"));
        }
        let mut work = run.work.lock().unwrap();
        if let Work::Ready(_) = &*work {
            let Work::Ready(prepared) = std::mem::replace(&mut *work, Work::Done) else {
                unreachable!("matched just above");
            };
            *work = Work::Running(prepared.into_work(run.cancel.clone()));
        }
        let Work::Running(future) = &mut *work else {
            return Err(invalid("the run was already waited on to its end"));
        };
        let outcome = match u64::try_from(timeout_ms) {
            Err(_) => Some(runtime().block_on(future)),
            Ok(ms) => runtime()
                .block_on(async { tokio::time::timeout(Duration::from_millis(ms), future).await })
                .ok(),
        };
        let Some(outcome) = outcome else {
            return Err((REACTOR_ROBOT_PENDING, "the run of episodes goes on".into()));
        };
        *work = Work::Done;
        let (finished, failure) = match outcome {
            Ok(finished) => (finished, None),
            Err(stopped) => (stopped.finished, Some(run_failure(stopped.error))),
        };
        let results: Vec<EpisodeSummaryJson<'_>> =
            finished.iter().map(EpisodeSummaryJson::of).collect();
        let json = serde_json::to_string(&results).expect("episode results serialize");
        *results_json_out = CString::new(json).expect("JSON has no NUL").into_raw();
        failure.map_or(Ok(()), Err)
    })();
    match result {
        Ok(()) => REACTOR_ROBOT_OK,
        Err(failure) => fail(error_out, failure),
    }
}

/// Cancel `run`: the episode in progress stops, and no other starts. A
/// `before_each` or a `start_episode` in flight finishes first. The run then
/// attempts to end the episode in progress as aborted, and its wait returns
/// `REACTOR_ROBOT_CANCELLED` with the episodes that finished before. Wait on
/// it to its end to know the abort attempt finished. If ending the episode
/// fails, the original outcome is preserved and the episode may remain
/// running. A run that already ended keeps its outcome. Null is accepted.
///
/// May be called from any thread, while another waits on the run.
///
/// # Safety
///
/// `run` must be null or a live run.
#[no_mangle]
pub unsafe extern "C" fn reactor_episodes_run_cancel(run: *mut ReactorEpisodesRun) {
    if let Some(run) = run.as_ref() {
        run.cancel.cancel();
    }
}

/// Release a run. Null is accepted.
///
/// A run not waited on to its end is cancelled, and finishes in the
/// background: it attempts to end the episode in progress as aborted, and
/// calls `before_each` no more. If ending it fails, the episode may remain
/// running.
///
/// # Safety
///
/// `run` must be null or a live run, not in use on another thread, and must
/// not be used again.
#[no_mangle]
pub unsafe extern "C" fn reactor_episodes_run_free(run: *mut ReactorEpisodesRun) {
    if run.is_null() {
        return;
    }
    let run = Box::from_raw(run);
    run.cancel.cancel();
    if let Work::Running(future) = run.work.into_inner().unwrap() {
        // Cancelled, it calls no host callback again: it only aborts the
        // episode in progress.
        runtime().spawn(async move {
            let _ = future.await;
        });
    }
}
