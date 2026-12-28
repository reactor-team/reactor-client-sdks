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
    reactor_episodes_run_cancel, reactor_episodes_run_free, reactor_episodes_run_wait,
    reactor_robot_camera, reactor_robot_capture_begin, reactor_robot_clock_now_us,
    reactor_robot_connect, reactor_robot_connect_cancel, reactor_robot_connect_free,
    reactor_robot_connect_wait, reactor_robot_destroy, reactor_robot_end_episode,
    reactor_robot_end_episode_with, reactor_robot_episode_record, reactor_robot_episode_run,
    reactor_robot_episode_steps, reactor_robot_episodes_run, reactor_robot_execute,
    reactor_robot_halt, reactor_robot_halted, reactor_robot_media_received,
    reactor_robot_on_actions, reactor_robot_on_connection, reactor_robot_on_episode,
    reactor_robot_on_hold, reactor_robot_resume, reactor_robot_run_stats, reactor_robot_run_wait,
    reactor_robot_send, reactor_robot_send_pending, reactor_robot_session_id, reactor_robot_set,
    reactor_robot_set_begin, reactor_robot_set_cancel, reactor_robot_set_free,
    reactor_robot_set_wait, reactor_robot_start, reactor_robot_start_episode, reactor_robot_state,
    reactor_robot_stop, ReactorCapture, ReactorEpisodeRun, ReactorEpisodesRun,
    ReactorPendingOutcome, ReactorRobot, ReactorRobotActionRow, ReactorRobotActions,
    ReactorRobotConnect, ReactorRobotConnectionEvent, ReactorRobotFrame, ReactorRobotHold,
    ReactorRobotSet, REACTOR_ROBOT_ROW_PLAYED,
};

/// The version of the C ABI `libreactor_robot` exposes, reported by
/// [`reactor_robot_abi_version`] and defined as `REACTOR_ROBOT_ABI_VERSION`
/// in `reactor_robot.h`.
///
/// Bump it when an existing declaration changes or is removed: a parameter
/// added or removed, a type changed, a return value repurposed, a function
/// taken out. Do **not** bump it when a function is added: a binding built
/// against the older version calls every function it knows about exactly as
/// before.
///
/// It continues the numbering of `libreactor_ffi`'s `REACTOR_ABI_VERSION`,
/// which carried these functions up to version 6.
///
/// 7: the execute callback (`reactor_robot_execute_fn`) returns an `int`,
/// `REACTOR_ROBOT_ROW_PLAYED` for a row the robot played.
/// `reactor_episodes_run_wait` takes a `timeout_ms`, and stores the episodes
/// that finished also when the run stopped on an error.
/// `ReactorRobotActions` ends with `capture_to_action_ms` and
/// `has_capture_to_action_ms`.
pub const ABI_VERSION: u32 = 7;

/// The ABI version, so a binding can refuse a library it was not built for.
///
/// The ABI parity check compares the hand-written copies of this ABI by
/// function name; arity and types are not checked. A callback whose return
/// type changed still links and still resolves, and then reads a value the
/// other side never wrote. This is the guard that turns that into a message.
///
/// Takes no handle and no lock: it is readable before anything is created.
#[no_mangle]
pub extern "C" fn reactor_robot_abi_version() -> u32 {
    ABI_VERSION
}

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

#[cfg(test)]
mod tests {
    use super::*;

    /// The version exists twice: here as a constant, and in the header as the
    /// REACTOR_ROBOT_ABI_VERSION macro a binding compiles against. This test
    /// keeps the two copies one number.
    #[test]
    fn the_headers_macro_matches_the_version_this_library_reports() {
        const MARKER: &str = "#define REACTOR_ROBOT_ABI_VERSION ";
        let header = include_str!("../include/reactor_robot.h");
        assert_eq!(
            header.matches(MARKER).count(),
            1,
            "reactor_robot.h must define REACTOR_ROBOT_ABI_VERSION exactly once"
        );
        let declared: u32 = header
            .split(MARKER)
            .nth(1)
            .and_then(|rest| rest.lines().next())
            .expect("unreachable: the marker was just counted")
            .trim()
            .parse()
            .expect("REACTOR_ROBOT_ABI_VERSION must be an integer");
        assert_eq!(
            declared, ABI_VERSION,
            "reactor_robot.h defines REACTOR_ROBOT_ABI_VERSION as {declared}, lib.rs \
             reports {ABI_VERSION}. Bump both, or neither."
        );
        assert_eq!(reactor_robot_abi_version(), ABI_VERSION);
    }
}
