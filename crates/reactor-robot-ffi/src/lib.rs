//! The Reactor Robot SDK's C ABI, which `libreactor_robot` exports.
//!
//! The [`Robot`](reactor_robot::Robot) and the
//! [`Operator`](reactor_robot::Operator) of the `reactor-robot` crate behind
//! the `reactor_robot_*`, `reactor_operator_*`, `reactor_capture_*`,
//! `reactor_episode_run_*` and `reactor_episodes_run_*` functions that `include/reactor_robot.h` declares.
//! Language bindings load the library beside `libreactor_ffi`, or on its own:
//! each library carries its own async runtime and its own libwebrtc, and
//! neither calls the other.
//!
//! * [`robot`] — a robot connected to a policy model: its captures, its
//!   actions, the loop the SDK runs for it, and its episodes.
//! * [`operator`] — an operator joined to a robot's running session.
//!
//! A string this library returns is released with
//! [`reactor_robot_free_string`], never with `libreactor_ffi`'s
//! `reactor_free_string`: each library releases only what it allocated.
//!
//! The library itself is the `reactor-robot-lib` package in `lib/`, which
//! re-exports this crate; its `Cargo.toml` says why it is a package of its
//! own.

use std::ffi::CString;
use std::os::raw::c_char;

pub mod operator;
pub mod robot;

pub use self::operator::{
    reactor_operator_actions_free, reactor_operator_commands, reactor_operator_connect,
    reactor_operator_destroy, reactor_operator_end_episode, reactor_operator_episode_ended,
    reactor_operator_episode_free, reactor_operator_episode_next, reactor_operator_episodes,
    reactor_operator_episodes_close, reactor_operator_episodes_free,
    reactor_operator_episodes_next, reactor_operator_on_actions, reactor_operator_on_episode,
    reactor_operator_on_frame, reactor_operator_send_command, reactor_operator_start_episode,
    reactor_operator_watch, ReactorOperator, ReactorOperatorEpisode, ReactorOperatorEpisodes,
};
pub use self::robot::{
    reactor_capture_frame, reactor_capture_free, reactor_capture_state_json,
    reactor_capture_time_us, reactor_episode_run_free, reactor_episode_run_wait,
    reactor_episodes_run_free, reactor_episodes_run_wait, reactor_robot_camera,
    reactor_robot_capture_begin, reactor_robot_clock_now_us, reactor_robot_connect,
    reactor_robot_connect_cancel, reactor_robot_connect_free, reactor_robot_connect_wait,
    reactor_robot_destroy, reactor_robot_end_episode, reactor_robot_episode_record,
    reactor_robot_episode_run, reactor_robot_episode_steps, reactor_robot_episodes_run,
    reactor_robot_execute, reactor_robot_media_received, reactor_robot_on_actions,
    reactor_robot_on_connection, reactor_robot_on_episode, reactor_robot_on_hold,
    reactor_robot_run_stats, reactor_robot_run_wait, reactor_robot_send,
    reactor_robot_send_pending, reactor_robot_session_id, reactor_robot_set,
    reactor_robot_set_begin, reactor_robot_set_cancel, reactor_robot_set_free,
    reactor_robot_set_wait, reactor_robot_start, reactor_robot_start_episode, reactor_robot_state,
    reactor_robot_stop, ReactorCapture, ReactorEpisodeRun, ReactorEpisodesRun,
    ReactorPendingOutcome, ReactorRobot, ReactorRobotActionRow, ReactorRobotActions,
    ReactorRobotConnect, ReactorRobotConnectionEvent, ReactorRobotFrame, ReactorRobotHold,
    ReactorRobotSet,
};

/// Release a string this library returned: an `error_out` message, or the
/// JSON or text a `reactor_robot_*` or `reactor_operator_*` call returns for
/// the caller to release.
///
/// # Safety
///
/// `s` must be null (no-op) or a pointer this library returned for the
/// caller to release, not already released. A string from `libreactor_ffi`
/// goes to its own `reactor_free_string` instead.
#[no_mangle]
pub unsafe extern "C" fn reactor_robot_free_string(s: *mut c_char) {
    if !s.is_null() {
        drop(CString::from_raw(s));
    }
}
