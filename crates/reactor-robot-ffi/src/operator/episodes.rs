//! The operator's episode stream through the C ABI: the episodes that start
//! from the moment it was made, each with its actions, as
//! [`Operator::episodes`](reactor_robot::Operator::episodes) hands them out.
//!
//! The host pulls: [`reactor_operator_episodes_next`] takes the next episode
//! and [`reactor_operator_episode_next`] the next actions of one, each with a
//! timeout. The stream and the per-episode queues are the library's, so the
//! rules of which actions go to which episode, and which are dropped, are the
//! same for every binding. The callback given to
//! [`reactor_operator_episodes`], if any, only says when to pull again.

use std::os::raw::{c_char, c_int, c_void};
use std::sync::Arc;
use std::time::Duration;

use reactor_robot::{JoinedActions, OperatorEpisode, OperatorEpisodes, Pulled};

use reactor_ffi_support::callbacks::{CallbackGate, Quiescence};
use reactor_ffi_support::error::fail;
use reactor_ffi_support::strings::c_string;

use super::{boundary_json, ended_json, JoinedView, ReactorOperator, ReactorOperatorActions};
use crate::robot::{invalid, REACTOR_ROBOT_OK, REACTOR_ROBOT_PENDING};

/// A stream of the episodes an operator follows, from
/// [`reactor_operator_episodes`]. Released with
/// [`reactor_operator_episodes_free`]; it may outlive the operator.
pub struct ReactorOperatorEpisodes {
    episodes: OperatorEpisodes,
    /// Guards the ready callback. Retired by
    /// [`reactor_operator_episodes_free`].
    gate: Arc<CallbackGate>,
}

/// One episode of a stream, from [`reactor_operator_episodes_next`].
/// Released with [`reactor_operator_episode_free`]; it may outlive the stream
/// and the operator.
pub struct ReactorOperatorEpisode {
    episode: OperatorEpisode,
}

/// The callback that says something changed that a take on a stream, or on
/// one of its episodes, may give.
pub type ReactorOperatorEpisodesReadyFn = unsafe extern "C" fn(*mut c_void);

/// Actions [`reactor_operator_episode_next`] hands out: the C view first, so
/// a pointer to it is a pointer to the whole, then the storage it points
/// into.
#[repr(C)]
struct OwnedActions {
    raw: ReactorOperatorActions,
    _view: JoinedView,
    _joined: Box<JoinedActions>,
}

/// `timeout_ms` as a wait: negative for as long as it takes, 0 only looks.
fn timeout(timeout_ms: i64) -> Option<Duration> {
    u64::try_from(timeout_ms).ok().map(Duration::from_millis)
}

/// Start a stream of the episodes that start from now on, each with its
/// actions, and store it in `*episodes_out`.
///
/// * An episode is handed over when its start arrives: only the starts heard
///   after this call.
/// * The actions of the episode running go to it, in the order they arrived.
///   Actions of an episode whose start the stream did not hear, such as those
///   of an episode that ran when it was made, are left out; so are actions of
///   the episode that arrive after its end.
/// * Each episode holds up to `maxsize` actions not taken yet, and drops the
///   oldest when one more arrives.
/// * The stream holds up to `maxsize` episodes not taken yet. When one more
///   starts, the oldest episode not taken yet is discarded, with its actions.
///   Only the newest episode can still be running, so a discarded episode has
///   always closed: at its end, or at the next start. The episode running and
///   the episodes already taken are never discarded.
/// * An episode closes at its end, with how it ended; at the next start, with
///   no end; or when the stream closes ([`reactor_operator_episodes_close`])
///   or the operator is destroyed, with no end. Closing the stream detaches
///   it.
///
/// The stream is fed on the thread of the actions callback, from the queue
/// that hands that callback the actions and the episode callback the
/// boundaries, in the order the model sent them, whether those callbacks are
/// set or not.
///
/// `ready`, when not null, is called with `user_data` each time something
/// changed that a take on this stream, or on one of its episodes, may give:
/// an episode handed over, actions for one, an episode closed, the stream
/// closed. It runs on the thread of the actions callback, or on the thread
/// that closes, with no lock held; it must return quickly, may be called with
/// nothing new to take, and may take with a timeout of 0, never more. It and
/// its `user_data` stay callable until [`reactor_operator_episodes_free`]
/// returns 0, and are never called after.
///
/// # Errors
///
/// `REACTOR_ROBOT_INVALID_ARGUMENT` for a null `operator` or `episodes_out`,
/// or a `maxsize` of 0; `*episodes_out` is then untouched.
///
/// # Safety
///
/// `operator` must be null or a live operator. `episodes_out` and `error_out`
/// must be null or writable. `user_data` must be safe to use from the SDK's
/// threads.
#[no_mangle]
pub unsafe extern "C" fn reactor_operator_episodes(
    operator: *mut ReactorOperator,
    maxsize: usize,
    ready: Option<ReactorOperatorEpisodesReadyFn>,
    user_data: *mut c_void,
    episodes_out: *mut *mut ReactorOperatorEpisodes,
    error_out: *mut *mut c_char,
) -> c_int {
    let Some(operator) = operator.as_ref() else {
        return fail(error_out, invalid("operator is null"));
    };
    if episodes_out.is_null() {
        return fail(error_out, invalid("episodes_out is null"));
    }
    let Some(maxsize) = std::num::NonZeroUsize::new(maxsize) else {
        return fail(error_out, invalid("maxsize must be at least 1"));
    };
    let gate = Arc::new(CallbackGate::new());
    let episodes = match ready {
        None => operator.operator.episodes(maxsize),
        Some(ready) => {
            let gate = Arc::clone(&gate);
            // As an integer, so the closure is Send; the caller vouched for
            // the thread.
            let user_data = user_data as usize;
            operator.operator.episodes_with_waker(maxsize, move || {
                if let Some(_admitted) = gate.enter() {
                    // SAFETY: the host vouched for the callback and its
                    // user_data until free returns 0, which the gate keeps.
                    unsafe { ready(user_data as *mut c_void) };
                }
            })
        }
    };
    *episodes_out = Box::into_raw(Box::new(ReactorOperatorEpisodes { episodes, gate }));
    REACTOR_ROBOT_OK
}

/// Take the oldest episode the stream handed over and nobody took yet,
/// waiting up to `timeout_ms` milliseconds for one (negative: for as long as
/// it takes; 0: only look).
///
/// On `REACTOR_ROBOT_OK`, stores the episode in `*episode_out`, released with
/// [`reactor_operator_episode_free`], and, when `started_json_out` is not
/// null, its start there, a JSON object as
/// [`reactor_operator_on_episode`](super::reactor_operator_on_episode) hands
/// one over, released with
/// [`reactor_robot_free_string`](crate::reactor_robot_free_string). Stores
/// null in both once the stream closed and every episode it handed over was
/// taken: nothing more will come.
///
/// # Errors
///
/// `REACTOR_ROBOT_PENDING` when the wait ended at its timeout; nothing is
/// stored. `REACTOR_ROBOT_INVALID_ARGUMENT` for a null `episodes` or
/// `episode_out`.
///
/// # Safety
///
/// `episodes` must be null or a live stream, not freed while this waits.
/// `episode_out`, `started_json_out` and `error_out` must be null or
/// writable. With a timeout other than 0, must not be called from inside a
/// callback of this library.
#[no_mangle]
pub unsafe extern "C" fn reactor_operator_episodes_next(
    episodes: *mut ReactorOperatorEpisodes,
    timeout_ms: i64,
    episode_out: *mut *mut ReactorOperatorEpisode,
    started_json_out: *mut *mut c_char,
    error_out: *mut *mut c_char,
) -> c_int {
    let Some(episodes) = episodes.as_ref() else {
        return fail(error_out, invalid("episodes is null"));
    };
    if episode_out.is_null() {
        return fail(error_out, invalid("episode_out is null"));
    }
    let (episode, started) = match episodes.episodes.next(timeout(timeout_ms)) {
        Pulled::Pending => {
            return fail(
                error_out,
                (REACTOR_ROBOT_PENDING, "no episode yet".to_string()),
            )
        }
        Pulled::Ended => (std::ptr::null_mut(), std::ptr::null_mut()),
        Pulled::Item(episode) => {
            let started = reactor_robot::EpisodeMessage::Started(episode.episode().clone());
            let json = c_string(&boundary_json(&started).to_string()).into_raw();
            (
                Box::into_raw(Box::new(ReactorOperatorEpisode { episode })),
                json,
            )
        }
    };
    *episode_out = episode;
    if !started_json_out.is_null() {
        *started_json_out = started;
    } else if !started.is_null() {
        drop(std::ffi::CString::from_raw(started));
    }
    REACTOR_ROBOT_OK
}

/// Stop receiving episodes: the stream detaches, the episodes not taken yet
/// are dropped, and the episode running closes with no end, so it receives no
/// more actions; those it holds can still be taken. Idempotent; null is
/// accepted. The ready callback is called once more, by the first close only:
/// closing a closed stream calls it no more, so a ready callback may close its
/// own stream.
///
/// # Safety
///
/// `episodes` must be null or a live stream.
#[no_mangle]
pub unsafe extern "C" fn reactor_operator_episodes_close(episodes: *mut ReactorOperatorEpisodes) {
    if let Some(episodes) = episodes.as_ref() {
        episodes.episodes.close();
    }
}

/// Close the stream, as [`reactor_operator_episodes_close`] does, and release
/// it, and with it the right to call its ready callback. Episodes taken from
/// it stay valid and must still be freed.
///
/// Returns 0 when the ready callback is not running and will never start:
/// only then may the host release what it refers to. Returns -1 when it is
/// still running and could not be waited for, because the host is wedged
/// inside it or because this was called from inside it; the stream is still
/// released, but the callback must be kept alive. The ready callback is
/// never called again once this is called, not even by its own close, so a
/// ready callback may free its own stream; that call returns -1. Null is
/// accepted and returns 0.
///
/// # Safety
///
/// `episodes` must be null or a live stream, not in use on another thread,
/// and must not be used again.
#[no_mangle]
pub unsafe extern "C" fn reactor_operator_episodes_free(
    episodes: *mut ReactorOperatorEpisodes,
) -> c_int {
    if episodes.is_null() {
        return 0;
    }
    let episodes = Box::from_raw(episodes);
    // Retired before the close, so the close's wake-up cannot call the
    // callback again: not even when this free runs inside it.
    let quiescence = episodes.gate.retire();
    episodes.episodes.close();
    drop(episodes);
    match quiescence {
        Quiescence::Complete => 0,
        Quiescence::Incomplete => -1,
    }
}

/// Take the oldest actions of `episode` nobody took yet, waiting up to
/// `timeout_ms` milliseconds for some (negative: for as long as it takes; 0:
/// only look).
///
/// On `REACTOR_ROBOT_OK`, stores the actions in `*actions_out`, joined to the
/// frames of the capture their step observed as the actions callback hands
/// them over, and valid until released with [`reactor_operator_actions_free`];
/// or null once the episode closed and every actions it held was taken:
/// nothing more will come, and [`reactor_operator_episode_ended`] tells how it
/// ended.
///
/// # Errors
///
/// `REACTOR_ROBOT_PENDING` when the wait ended at its timeout; nothing is
/// stored. `REACTOR_ROBOT_INVALID_ARGUMENT` for a null `episode` or
/// `actions_out`.
///
/// # Safety
///
/// `episode` must be null or a live episode, not freed while this waits.
/// `actions_out` and `error_out` must be null or writable. With a timeout
/// other than 0, must not be called from inside a callback of this library.
#[no_mangle]
pub unsafe extern "C" fn reactor_operator_episode_next(
    episode: *mut ReactorOperatorEpisode,
    timeout_ms: i64,
    actions_out: *mut *mut ReactorOperatorActions,
    error_out: *mut *mut c_char,
) -> c_int {
    let Some(episode) = episode.as_ref() else {
        return fail(error_out, invalid("episode is null"));
    };
    if actions_out.is_null() {
        return fail(error_out, invalid("actions_out is null"));
    }
    *actions_out = match episode.episode.next(timeout(timeout_ms)) {
        Pulled::Pending => {
            return fail(
                error_out,
                (REACTOR_ROBOT_PENDING, "no actions yet".to_string()),
            )
        }
        Pulled::Ended => std::ptr::null_mut(),
        Pulled::Item(joined) => {
            // Boxed first: the view points into its heap storage, which stays
            // where it is as the box moves.
            let joined = Box::new(joined);
            let view = JoinedView::new(&joined);
            let raw = view.raw(&joined);
            let owned = Box::into_raw(Box::new(OwnedActions {
                raw,
                _view: view,
                _joined: joined,
            }));
            owned.cast::<ReactorOperatorActions>()
        }
    };
    REACTOR_ROBOT_OK
}

/// Release actions [`reactor_operator_episode_next`] handed out. Null is
/// accepted.
///
/// # Safety
///
/// `actions` must be null or actions [`reactor_operator_episode_next`] handed
/// out, not already released; nothing may point into them afterwards.
#[no_mangle]
pub unsafe extern "C" fn reactor_operator_actions_free(actions: *mut ReactorOperatorActions) {
    if !actions.is_null() {
        drop(Box::from_raw(actions.cast::<OwnedActions>()));
    }
}

/// Store how `episode` ended in `*ended_json_out`, a JSON object as
/// [`reactor_operator_on_episode`](super::reactor_operator_on_episode) hands
/// an end over, released with
/// [`reactor_robot_free_string`](crate::reactor_robot_free_string); or null
/// until the model announced its end, and for good when the stream or the
/// operator closed, or the next episode started, before its end was heard.
///
/// # Errors
///
/// `REACTOR_ROBOT_INVALID_ARGUMENT` for a null `episode` or `ended_json_out`.
///
/// # Safety
///
/// `episode` must be null or a live episode. `ended_json_out` and
/// `error_out` must be null or writable.
#[no_mangle]
pub unsafe extern "C" fn reactor_operator_episode_ended(
    episode: *mut ReactorOperatorEpisode,
    ended_json_out: *mut *mut c_char,
    error_out: *mut *mut c_char,
) -> c_int {
    let Some(episode) = episode.as_ref() else {
        return fail(error_out, invalid("episode is null"));
    };
    if ended_json_out.is_null() {
        return fail(error_out, invalid("ended_json_out is null"));
    }
    *ended_json_out = match episode.episode.ended() {
        Some(ended) => c_string(&ended_json(&ended).to_string()).into_raw(),
        None => std::ptr::null_mut(),
    };
    REACTOR_ROBOT_OK
}

/// Release an episode. Actions taken from it stay valid until released.
/// Null is accepted.
///
/// # Safety
///
/// `episode` must be null or a live episode, not in use on another thread,
/// and must not be used again.
#[no_mangle]
pub unsafe extern "C" fn reactor_operator_episode_free(episode: *mut ReactorOperatorEpisode) {
    if !episode.is_null() {
        drop(Box::from_raw(episode));
    }
}
