//! The operator's C ABI: an [`Operator`] joined to a robot's running session,
//! and the outputs it watches.
//!
//! A [`ReactorOperator`] comes from [`reactor_operator_connect`] and is
//! released with [`reactor_operator_destroy`]. Its calls return the same
//! `REACTOR_ROBOT_*` statuses as the robot's, and store a message in
//! `error_out` the same way.
//!
//! The frames its transport decodes on the watched outputs feed the operator:
//! each one reaches the callback set with [`reactor_operator_on_frame`], and
//! each step's actions reach the callback set with
//! [`reactor_operator_on_actions`] joined to the frames of the capture the step
//! observed. That callback runs on one thread of the SDK, never the caller's,
//! one call at a time; its pointer and its `user_data` stay callable until
//! [`reactor_operator_destroy`] returns 0, and are never called after, through
//! the same [`CallbackGate`] as the robot's.
//!
//! Each boundary of an episode reaches the callback set with
//! [`reactor_operator_on_episode`], as JSON, on the thread of the actions
//! callback and in the order the model sent both. An operator may start an
//! episode with [`reactor_operator_start_episode`], and end the one running,
//! with how it turned out, with [`reactor_operator_end_episode`].
//!
//! [`reactor_operator_episodes`] starts a stream of the episodes that start
//! from then on, each with its actions, which the host pulls with
//! [`reactor_operator_episodes_next`] and [`reactor_operator_episode_next`].
//!
//! An operator sends the model's other commands with
//! [`reactor_operator_send_command`]: only those the model's `joined` lists
//! for its role, which [`reactor_operator_commands`] returns.

use std::ffi::CString;
use std::os::raw::{c_char, c_int, c_void};
use std::sync::{Arc, Mutex, OnceLock, Weak};

use futures::channel::mpsc::UnboundedReceiver;
use futures::StreamExt;
use reactor_core::http::StaticAuth;
use reactor_core::peer::PeerEvent;
use reactor_core::reactor::ReactorDeps;
use reactor_core::runtime::TokioPlatform;
use reactor_robot::{
    CommandError, EpisodeEnd, EpisodeEnded, EpisodeMessage, EpisodeResult, EpisodeStart,
    JoinedActions, Operator, OperatorConfig, OperatorError,
};

use reactor_ffi_support::callbacks::{CallbackGate, Quiescence};
use reactor_ffi_support::error::{fail, Failure};
use reactor_ffi_support::http::ReqwestHttpClient;
use reactor_ffi_support::peer::{self, ReactorWebRtcPeerTransport};
use reactor_ffi_support::runtime::{runtime, spawn_tracked, TaskSet};
use reactor_ffi_support::strings::c_string;

use crate::robot::{
    episode_failure, invalid, required_str, stop_tasks, ActionsView, ReactorRobotActions,
    StartConfig, REACTOR_ROBOT_COMMAND_NOT_ALLOWED, REACTOR_ROBOT_CORE_ERROR,
    REACTOR_ROBOT_INVALID_ARGUMENT, REACTOR_ROBOT_NOT_CONNECTED, REACTOR_ROBOT_OK,
    REACTOR_ROBOT_UNKNOWN_TRACK,
};

mod episodes;

pub use episodes::{
    reactor_operator_actions_free, reactor_operator_episode_ended, reactor_operator_episode_free,
    reactor_operator_episode_next, reactor_operator_episodes, reactor_operator_episodes_close,
    reactor_operator_episodes_free, reactor_operator_episodes_next, ReactorOperatorEpisode,
    ReactorOperatorEpisodes, ReactorOperatorEpisodesReadyFn,
};

/// An operator joined to a robot's session.
pub struct ReactorOperator {
    operator: Arc<Operator>,
    /// Guards the actions callback. Retired by [`reactor_operator_destroy`].
    gate: Arc<CallbackGate>,
    /// The peer-event pump, the ICE flush, the heartbeat and the client-stats
    /// reporter, stopped by [`reactor_operator_destroy`].
    tasks: TaskSet,
}

impl ReactorOperator {
    /// The operator, for a test to feed it the frames its transport would.
    #[doc(hidden)]
    pub fn operator(&self) -> &Arc<Operator> {
        &self.operator
    }
}

/// What [`reactor_operator_connect`] reads from its JSON.
#[derive(Debug, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct ConnectConfig {
    api_url: String,
    session_id: String,
    #[serde(default)]
    jwt: Option<String>,
    #[serde(default)]
    local: bool,
    #[serde(default)]
    frame_window_ms: Option<f64>,
    /// Missing: [`OPERATOR_ROLE`](reactor_robot::OPERATOR_ROLE).
    #[serde(default)]
    role: Option<String>,
}

/// A frame of a watched output, as [`ReactorOperatorActions`] carries it for
/// a camera's view, and as [`reactor_operator_on_frame`] hands it over.
///
/// Borrowed for the duration of the callback: every pointer in it is invalid
/// once the callback returns, so copy what you keep.
#[repr(C)]
pub struct ReactorViewFrame {
    /// The camera's name, NUL-terminated; for an output that is no camera's
    /// view, handed to [`reactor_operator_on_frame`], the output's name.
    pub track: *const c_char,
    /// Width in pixels.
    pub width: u32,
    /// Height in pixels.
    pub height: u32,
    /// The pixels as the transport decoded them: BGRA, four bytes per pixel,
    /// rows top to bottom with no padding.
    pub data: *const u8,
    /// Bytes at `data`.
    pub len: usize,
    /// The stamp of the capture the frame shows: in actions, the actions'
    /// `capture_time_us`; handed to [`reactor_operator_on_frame`], the stamp
    /// its metadata carries, or -1 when it carries none.
    pub capture_time_us: i64,
}

/// A step's actions, as [`reactor_operator_on_actions`] hands them over:
/// joined to the frames of the capture the step observed.
///
/// Borrowed for the duration of the callback: every pointer in it is invalid
/// once the callback returns, so copy what you keep.
#[repr(C)]
pub struct ReactorOperatorActions {
    /// The actions, as the robot's callback gets them.
    pub actions: ReactorRobotActions,
    /// `frame_count` frames, one per watched camera whose frame of the
    /// observation was found, ordered by camera name; null when none.
    pub frames: *const ReactorViewFrame,
    /// Number of frames.
    pub frame_count: usize,
    /// `missing_count` NUL-terminated names of the watched cameras with no
    /// frame of the observation, ordered by name; null when none.
    pub missing: *const *const c_char,
    /// Number of missing cameras.
    pub missing_count: usize,
}

/// The callback the frames of watched outputs are handed to, each as a
/// [`ReactorViewFrame`] borrowed for the call. Its `track` is the camera's
/// name for a camera's view, or the output's name for any other output; its
/// `capture_time_us` is -1 when the frame carries no stamp.
pub type ReactorOperatorOnFrameFn = unsafe extern "C" fn(*const ReactorViewFrame, *mut c_void);

/// The callback joined actions are handed to.
pub type ReactorOperatorOnActionsFn =
    unsafe extern "C" fn(*const ReactorOperatorActions, *mut c_void);

/// The callback episode boundaries are handed to, as a NUL-terminated JSON
/// object borrowed for the duration of the call.
pub type ReactorOperatorOnEpisodeFn = unsafe extern "C" fn(*const c_char, *mut c_void);

/// `ended` as JSON: `type` `episode_ended`, `episode_id`, `result`,
/// `reason`, `detail`, `steps` and `duration_ms`.
fn ended_json(ended: &EpisodeEnded) -> serde_json::Value {
    serde_json::json!({
        "type": "episode_ended",
        "episode_id": ended.id,
        "result": ended.result,
        "reason": ended.reason,
        "detail": ended.detail,
        "steps": ended.steps,
        "duration_ms": ended.duration_ms,
    })
}

/// `boundary` as JSON: for a start, `type` `episode_started`, `episode_id`,
/// `task`, `seed` and `metadata`; for an end, as [`ended_json`].
pub(crate) fn boundary_json(boundary: &EpisodeMessage) -> serde_json::Value {
    match boundary {
        EpisodeMessage::Started(episode) => serde_json::json!({
            "type": "episode_started",
            "episode_id": episode.id,
            "task": episode.task,
            "seed": episode.seed,
            "metadata": episode.metadata,
        }),
        EpisodeMessage::Ended(ended) => ended_json(ended),
    }
}

/// What [`reactor_operator_end_episode`] and
/// [`reactor_robot_end_episode_with`](crate::reactor_robot_end_episode_with)
/// read from their JSON.
#[derive(Debug, Default, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct EndConfig {
    #[serde(default)]
    result: Option<String>,
    #[serde(default)]
    detail: Option<String>,
    #[serde(default)]
    episode_id: Option<u64>,
}

impl EndConfig {
    pub(crate) fn parse(raw: &str) -> Result<EpisodeEnd, String> {
        let value: serde_json::Value =
            serde_json::from_str(raw).map_err(|e| format!("episode end is not JSON: {e}"))?;
        if !value.is_object() {
            return Err("episode end must be a JSON object".into());
        }
        let config: EndConfig =
            serde_json::from_value(value).map_err(|e| format!("episode end is not valid: {e}"))?;
        let result = match config.result.as_deref() {
            None => None,
            Some(name) => Some(EpisodeResult::parse(name).ok_or_else(|| {
                format!(
                    "episode end is not valid: result must be success, failure or aborted, got {name:?}"
                )
            })?),
        };
        Ok(EpisodeEnd {
            result,
            detail: config.detail,
            episode_id: config.episode_id,
        })
    }
}

/// The C view of joined actions, with the storage its pointers point into.
struct JoinedView {
    actions: ActionsView,
    tracks: Vec<CString>,
    frames: Vec<ReactorViewFrame>,
    missing: (Vec<CString>, Vec<*const c_char>),
}

impl JoinedView {
    fn new(joined: &JoinedActions) -> JoinedView {
        let tracks: Vec<CString> = joined.frames.keys().map(|t| c_string(t)).collect();
        let frames = joined
            .frames
            .values()
            .zip(&tracks)
            .map(|(frame, track)| ReactorViewFrame {
                track: track.as_ptr(),
                width: frame.width,
                height: frame.height,
                data: frame.data.as_ptr(),
                len: frame.data.len(),
                capture_time_us: frame
                    .capture_time_us
                    .unwrap_or(joined.actions.capture_time_us),
            })
            .collect();
        let missing: Vec<CString> = joined.missing.iter().map(|m| c_string(m)).collect();
        let pointers = missing.iter().map(|m| m.as_ptr()).collect();
        JoinedView {
            actions: ActionsView::new(&joined.actions),
            tracks,
            frames,
            missing: (missing, pointers),
        }
    }

    fn raw(&self, joined: &JoinedActions) -> ReactorOperatorActions {
        debug_assert_eq!(self.tracks.len(), self.frames.len());
        let (_, missing) = &self.missing;
        ReactorOperatorActions {
            actions: self.actions.raw(&joined.actions),
            frames: if self.frames.is_empty() {
                std::ptr::null()
            } else {
                self.frames.as_ptr()
            },
            frame_count: self.frames.len(),
            missing: if missing.is_empty() {
                std::ptr::null()
            } else {
                missing.as_ptr()
            },
            missing_count: missing.len(),
        }
    }
}

impl ConnectConfig {
    fn parse(raw: &str) -> Result<ConnectConfig, String> {
        let value: serde_json::Value =
            serde_json::from_str(raw).map_err(|e| format!("operator config is not JSON: {e}"))?;
        if !value.is_object() {
            return Err("operator config must be a JSON object".into());
        }
        let config: ConnectConfig = serde_json::from_value(value)
            .map_err(|e| format!("operator config is not valid: {e}"))?;
        if config.role.as_deref() == Some("") {
            return Err("operator config is not valid: role must not be empty".into());
        }
        Ok(config)
    }

    fn operator_config(&self) -> Result<OperatorConfig, String> {
        let mut config =
            OperatorConfig::new(&self.api_url, &self.session_id).with_local(self.local);
        if let Some(role) = &self.role {
            config = config.with_role(role);
        }
        match self.frame_window_ms {
            None => Ok(config),
            Some(ms) if ms.is_finite() && ms >= 0.0 => {
                Ok(config.with_frame_window_us((ms * 1000.0).round() as i64))
            }
            Some(ms) => Err(format!(
                "operator config is not valid: frame_window_ms must be a finite number of zero or more, got {ms}"
            )),
        }
    }
}

fn operator_failure(error: OperatorError) -> Failure {
    let status = match error {
        OperatorError::NotConnected => REACTOR_ROBOT_NOT_CONNECTED,
        OperatorError::UnknownTrack { .. } => REACTOR_ROBOT_UNKNOWN_TRACK,
        OperatorError::Core(_) | OperatorError::Join(_) => REACTOR_ROBOT_CORE_ERROR,
    };
    (status, error.to_string())
}

/// Connect an operator on `deps`, with `peer_events` the events of
/// `deps.peer`.
///
/// The core of [`reactor_operator_connect`], with the transport left to the
/// caller, so a test can run it against a runtime played in-process.
#[doc(hidden)]
pub fn connect_operator_with_deps(
    config: OperatorConfig,
    deps: ReactorDeps,
    mut peer_events: UnboundedReceiver<PeerEvent>,
) -> Result<Box<ReactorOperator>, (c_int, String)> {
    let operator = Arc::new(Operator::new(deps, config));
    let tasks: TaskSet = Arc::new(Mutex::new(Vec::new()));
    let reactor = operator.reactor().clone();
    spawn_tracked(&tasks, async move {
        while let Some(event) = peer_events.next().await {
            reactor.handle_peer_event(event).await;
        }
    });
    let reactor = operator.reactor().clone();
    spawn_tracked(&tasks, async move { reactor.run_ice_flush().await });

    let handle = Box::new(ReactorOperator {
        operator,
        gate: Arc::new(CallbackGate::new()),
        tasks,
    });
    match runtime().block_on(handle.operator.connect()) {
        Ok(()) => {
            let reactor = handle.operator.reactor().clone();
            spawn_tracked(&handle.tasks, async move { reactor.run_heartbeat().await });
            let reactor = handle.operator.reactor().clone();
            spawn_tracked(
                &handle.tasks,
                async move { reactor.run_client_stats().await },
            );
            Ok(handle)
        }
        Err(error) => {
            stop_tasks(&handle.tasks);
            Err(operator_failure(error))
        }
    }
}

/// Join a robot's running session as an operator, and wait until it is ready.
///
/// `config_json` is a JSON object: `api_url` and `session_id` (strings,
/// required), `jwt` (string or null: the token that authorizes joining the
/// session; null for a local runtime) and `local` (bool, default false: talk
/// to a local runtime's HTTP API) and `frame_window_ms` (number of zero or
/// more, default 2000: how far back, in capture time, the frames of each
/// watched view are kept to join actions to). An unknown key is refused.
///
/// The frames the transport decodes on the watched camera views feed the
/// operator, for [`reactor_operator_on_actions`] to join.
///
/// Blocks until the session is ready, or until joining fails. Every output
/// stays paused until [`reactor_operator_watch`], so no media arrives before.
/// On success stores the operator in `*operator_out` and returns
/// `REACTOR_ROBOT_OK`; otherwise leaves `*operator_out` untouched.
///
/// # Errors
///
/// `REACTOR_ROBOT_INVALID_ARGUMENT` for a null `config_json` or
/// `operator_out`, or a configuration that does not parse.
/// `REACTOR_ROBOT_CORE_ERROR` when the session is not found or not running, or
/// the transport fails.
///
/// # Safety
///
/// `config_json` must be null or a NUL-terminated string. `operator_out` must
/// be null or writable. `error_out` must be null or writable. Must not be
/// called from a thread of this library's async runtime.
#[no_mangle]
pub unsafe extern "C" fn reactor_operator_connect(
    config_json: *const c_char,
    operator_out: *mut *mut ReactorOperator,
    error_out: *mut *mut c_char,
) -> c_int {
    if operator_out.is_null() {
        return fail(error_out, invalid("operator_out is null"));
    }
    let config = match required_str(config_json, "config_json")
        .and_then(|raw| ConnectConfig::parse(raw).map_err(invalid))
    {
        Ok(config) => config,
        Err(failure) => return fail(error_out, failure),
    };
    let operator_config = match config.operator_config() {
        Ok(operator_config) => operator_config,
        Err(message) => return fail(error_out, invalid(message)),
    };

    // The operator is built after its transport, so the transport reaches it
    // through this slot; frames decoded before it is filled are dropped.
    let receiver: Arc<OnceLock<Weak<Operator>>> = Arc::new(OnceLock::new());
    let slot = Arc::clone(&receiver);
    let (peer_tx, peer_rx) = futures::channel::mpsc::unbounded::<PeerEvent>();
    let peer = ReactorWebRtcPeerTransport::with_max_message_size(
        peer_tx,
        peer::default_adm_mode(),
        peer::DEFAULT_MAX_MESSAGE_SIZE,
    )
    .with_frame_callback(move |output, data, width, height, _, _, metadata| {
        // On a decode thread of the transport: copy and hand over.
        if let Some(operator) = slot.get().and_then(Weak::upgrade) {
            operator.receive_frame(output, width, height, data.to_vec(), metadata);
        }
    });
    let deps = ReactorDeps {
        http: Arc::new(ReqwestHttpClient::new(config.local)),
        auth: Arc::new(StaticAuth(config.jwt.clone())),
        platform: Arc::new(TokioPlatform::new()),
        peer: Arc::new(peer),
    };
    match connect_operator_with_deps(operator_config, deps, peer_rx) {
        Ok(operator) => {
            let _ = receiver.set(Arc::downgrade(&operator.operator));
            *operator_out = Box::into_raw(operator);
            REACTOR_ROBOT_OK
        }
        Err(failure) => fail(error_out, failure),
    }
}

/// Watch exactly the tracks `names_json` names, a JSON array of strings, and
/// pause every other output.
///
/// A name of one of the model's cameras watches its view, `<camera>_view`;
/// any other name must be one of the model's outputs, and watches it. An empty
/// array pauses everything. Blocks until every pause and resume is sent. When
/// `watched_json_out` is not null and the call succeeds, stores there the
/// outputs now resumed, a JSON array in the model's order, for the caller to
/// release with [`reactor_robot_free_string`](crate::reactor_robot_free_string).
///
/// # Errors
///
/// `REACTOR_ROBOT_INVALID_ARGUMENT` for a null `operator` or `names_json`, or
/// JSON that is not an array of strings. `REACTOR_ROBOT_NOT_CONNECTED` once the
/// session is no longer ready, and `REACTOR_ROBOT_UNKNOWN_TRACK` for a name
/// that is neither a camera with a view nor an output; either way no track
/// changed. `REACTOR_ROBOT_CORE_ERROR` when a pause or resume failed; those
/// before it took effect.
///
/// # Safety
///
/// `operator` must be null or a live operator. `names_json` must be null or a
/// NUL-terminated string. `watched_json_out` and `error_out` must be null or
/// writable. Must not be called from a thread of this library's async runtime.
#[no_mangle]
pub unsafe extern "C" fn reactor_operator_watch(
    operator: *mut ReactorOperator,
    names_json: *const c_char,
    watched_json_out: *mut *mut c_char,
    error_out: *mut *mut c_char,
) -> c_int {
    let result = (|| {
        let operator = operator
            .as_ref()
            .ok_or_else(|| invalid("operator is null"))?;
        let raw = required_str(names_json, "names_json")?;
        let names: Vec<String> = serde_json::from_str(raw)
            .map_err(|e| invalid(format!("names must be a JSON array of strings: {e}")))?;
        runtime()
            .block_on(operator.operator.watch(&names))
            .map_err(operator_failure)
    })();
    match result {
        Ok(watched) => {
            if !watched_json_out.is_null() {
                let json = serde_json::Value::from(watched).to_string();
                *watched_json_out = CString::new(json)
                    .map(CString::into_raw)
                    .unwrap_or(std::ptr::null_mut());
            }
            REACTOR_ROBOT_OK
        }
        Err(failure) => fail(error_out, failure),
    }
}

/// Set the callback that receives the frames of the watched outputs, replacing
/// the one set before; null stops delivery. Returns
/// `REACTOR_ROBOT_INVALID_ARGUMENT` for a null `operator`.
///
/// Each frame is a [`ReactorViewFrame`] borrowed for the call. For a camera's
/// view, `track` is the camera's name and `capture_time_us` the stamp of the
/// capture the frame shows, as the frame's metadata carries it, or -1 when it
/// carries none; for any other output, `track` is the output's name and
/// `capture_time_us` is -1. An output not watched delivers nothing.
///
/// The callback runs on one thread of the SDK, never the caller's and not the
/// thread of the actions callback, in the order the frames arrived; one call
/// ends before the next begins. Up to 64 frames, and 128 MiB of them, wait for
/// it, and one more drops the oldest, so a slow callback sees fewer frames,
/// not older ones. Frames that arrive while no callback is set are dropped.
///
/// Every callback set, and its `user_data`, stays callable until
/// [`reactor_operator_destroy`] returns 0.
///
/// # Safety
///
/// `operator` must be null or a live operator. `user_data` must be safe to use
/// from the SDK's thread.
#[no_mangle]
pub unsafe extern "C" fn reactor_operator_on_frame(
    operator: *mut ReactorOperator,
    callback: Option<ReactorOperatorOnFrameFn>,
    user_data: *mut c_void,
) -> c_int {
    let Some(operator) = operator.as_ref() else {
        return REACTOR_ROBOT_INVALID_ARGUMENT;
    };
    let gate = Arc::clone(&operator.gate);
    // As an integer, so the closure is Send; the caller vouched for the thread.
    let user_data = user_data as usize;
    operator.operator.on_frame(move |track, frame| {
        let Some(callback) = callback else {
            return;
        };
        let track = c_string(track);
        let raw = ReactorViewFrame {
            track: track.as_ptr(),
            width: frame.width,
            height: frame.height,
            data: frame.data.as_ptr(),
            len: frame.data.len(),
            capture_time_us: frame.capture_time_us.unwrap_or(-1),
        };
        let Some(_admitted) = gate.enter() else {
            return;
        };
        callback(&raw, user_data as *mut c_void);
    });
    REACTOR_ROBOT_OK
}

/// Set the callback that receives the model's actions, each joined to the
/// frames of the capture its step observed, replacing the one set before;
/// null stops delivery. Returns `REACTOR_ROBOT_INVALID_ARGUMENT` for a null
/// `operator`.
///
/// For each watched camera's view, the frame stamped with the actions'
/// `capture_time_us`, if it is among the frames of the view's last
/// `frame_window_ms` of capture time, is in the frames; any other watched
/// camera is in the missing names.
///
/// The callback runs on one thread of the SDK, never the caller's, once per
/// `actions` message, in the order they arrived; one call ends before the next
/// begins. Up to 64 actions wait for it, and one more drops the oldest of them.
/// Actions that arrive while no callback is set are dropped. The callback may
/// set another callback.
///
/// Every callback set, and its `user_data`, stays callable until
/// [`reactor_operator_destroy`] returns 0.
///
/// # Safety
///
/// `operator` must be null or a live operator. `user_data` must be safe to use
/// from the SDK's thread.
#[no_mangle]
pub unsafe extern "C" fn reactor_operator_on_actions(
    operator: *mut ReactorOperator,
    callback: Option<ReactorOperatorOnActionsFn>,
    user_data: *mut c_void,
) -> c_int {
    let Some(operator) = operator.as_ref() else {
        return REACTOR_ROBOT_INVALID_ARGUMENT;
    };
    let gate = Arc::clone(&operator.gate);
    // As an integer, so the closure is Send; the caller vouched for the thread.
    let user_data = user_data as usize;
    operator.operator.on_actions(move |joined| {
        let Some(callback) = callback else {
            return;
        };
        let view = JoinedView::new(&joined);
        let raw = view.raw(&joined);
        let Some(_admitted) = gate.enter() else {
            return;
        };
        callback(&raw, user_data as *mut c_void);
    });
    REACTOR_ROBOT_OK
}

/// Set the callback that receives each boundary of an episode the model
/// announces, replacing the one set before; null stops delivery. Returns
/// `REACTOR_ROBOT_INVALID_ARGUMENT` for a null `operator`.
///
/// The callback gets a NUL-terminated JSON object, borrowed for the call: for
/// a start, `type` `"episode_started"`, `episode_id`, `task`, `seed` and
/// `metadata`; for an end, `type` `"episode_ended"`, `episode_id`, `result`,
/// `reason`, `detail`, `steps` and `duration_ms`. Absent fields are null.
///
/// It runs on the thread of the actions callback, one call at a time.
/// Boundaries and actions are delivered in the order received from the model:
/// an episode's start before its first actions, but actions of an episode may
/// still arrive after its end. A boundary is never
/// dropped to make room for actions; one that arrives while no callback is
/// set is dropped.
///
/// Every callback set, and its `user_data`, stays callable until
/// [`reactor_operator_destroy`] returns 0.
///
/// # Safety
///
/// `operator` must be null or a live operator. `user_data` must be safe to use
/// from the SDK's thread.
#[no_mangle]
pub unsafe extern "C" fn reactor_operator_on_episode(
    operator: *mut ReactorOperator,
    callback: Option<ReactorOperatorOnEpisodeFn>,
    user_data: *mut c_void,
) -> c_int {
    let Some(operator) = operator.as_ref() else {
        return REACTOR_ROBOT_INVALID_ARGUMENT;
    };
    let gate = Arc::clone(&operator.gate);
    // As an integer, so the closure is Send; the caller vouched for the thread.
    let user_data = user_data as usize;
    operator.operator.on_episode(move |boundary| {
        let Some(callback) = callback else {
            return;
        };
        let json = c_string(&boundary_json(&boundary).to_string());
        let Some(_admitted) = gate.enter() else {
            return;
        };
        callback(json.as_ptr(), user_data as *mut c_void);
    });
    REACTOR_ROBOT_OK
}

/// Start an episode from `operator`, and store its id in `*episode_id_out`.
///
/// `start_json` is null, for an episode with nothing asked of it, or a JSON
/// object: `task` (string), `seed` (integer) and `metadata` (object), each
/// optional. An unknown key is refused. Blocks until the model announced the
/// episode.
///
/// # Errors
///
/// `REACTOR_ROBOT_INVALID_ARGUMENT` for a null `operator` or
/// `episode_id_out`, or a `start_json` that does not parse.
/// `REACTOR_ROBOT_NOT_CONNECTED` once the operator left its session.
/// `REACTOR_ROBOT_CORE_ERROR` when the operator's role may not start
/// episodes, the model refused it (an episode already runs, or a field it
/// cannot take), or it announced no episode. `*episode_id_out` is untouched
/// on error.
///
/// # Safety
///
/// `operator` must be null or a live operator. `start_json` must be null or a
/// NUL-terminated string. `episode_id_out` and `error_out` must be null or
/// writable. Must not be called from a thread of this library's async
/// runtime, nor from inside a callback of this library.
#[no_mangle]
pub unsafe extern "C" fn reactor_operator_start_episode(
    operator: *mut ReactorOperator,
    start_json: *const c_char,
    episode_id_out: *mut u64,
    error_out: *mut *mut c_char,
) -> c_int {
    let result = (|| {
        let operator = operator
            .as_ref()
            .ok_or_else(|| invalid("operator is null"))?;
        if episode_id_out.is_null() {
            return Err(invalid("episode_id_out is null"));
        }
        let start = if start_json.is_null() {
            EpisodeStart::default()
        } else {
            StartConfig::parse(required_str(start_json, "start_json")?).map_err(invalid)?
        };
        let episode = runtime()
            .block_on(operator.operator.start_episode(&start))
            .map_err(episode_failure)?;
        *episode_id_out = episode.id;
        Ok(())
    })();
    match result {
        Ok(()) => REACTOR_ROBOT_OK,
        Err(failure) => fail(error_out, failure),
    }
}

/// End the episode running in `operator`'s session, whichever it is, with
/// how it turned out.
///
/// `end_json` is null, to declare nothing (the model records the episode as
/// aborted), or a JSON object: `result` (`"success"`, `"failure"` or
/// `"aborted"`), `detail` (string) and `episode_id` (the episode to end, and
/// no other that started since; a different one running counts as none),
/// each optional. An unknown key is refused. Blocks until the model announced the end; the robot hears it as
/// it hears any other, and plays no chunk of the episode after it.
///
/// When `ended_json_out` is not null, stores there how the episode ended, a
/// JSON object as [`reactor_operator_on_episode`] hands an end over, for the
/// caller to release with [`reactor_robot_free_string`](crate::reactor_robot_free_string);
/// or null when no episode ran, and nothing ended.
///
/// # Errors
///
/// `REACTOR_ROBOT_INVALID_ARGUMENT` for a null `operator`, or an `end_json`
/// that does not parse. `REACTOR_ROBOT_NOT_CONNECTED` once the operator left
/// its session. `REACTOR_ROBOT_CORE_ERROR` when the operator's role may not
/// end episodes, the model refused it for another reason than no episode
/// running, or it announced no end. `*ended_json_out` is untouched on error.
///
/// # Safety
///
/// `operator` must be null or a live operator. `end_json` must be null or a
/// NUL-terminated string. `ended_json_out` and `error_out` must be null or
/// writable. Must not be called from a thread of this library's async
/// runtime, nor from inside a callback of this library.
#[no_mangle]
pub unsafe extern "C" fn reactor_operator_end_episode(
    operator: *mut ReactorOperator,
    end_json: *const c_char,
    ended_json_out: *mut *mut c_char,
    error_out: *mut *mut c_char,
) -> c_int {
    let result = (|| {
        let operator = operator
            .as_ref()
            .ok_or_else(|| invalid("operator is null"))?;
        let end = if end_json.is_null() {
            EpisodeEnd::default()
        } else {
            EndConfig::parse(required_str(end_json, "end_json")?).map_err(invalid)?
        };
        runtime()
            .block_on(operator.operator.end_episode(&end))
            .map_err(episode_failure)
    })();
    match result {
        Ok(ended) => {
            if !ended_json_out.is_null() {
                *ended_json_out = match ended {
                    Some(ended) => c_string(&ended_json(&ended).to_string()).into_raw(),
                    None => std::ptr::null_mut(),
                };
            }
            REACTOR_ROBOT_OK
        }
        Err(failure) => fail(error_out, failure),
    }
}

fn command_failure(error: CommandError) -> Failure {
    let status = match error {
        CommandError::NotConnected => REACTOR_ROBOT_NOT_CONNECTED,
        CommandError::NotAllowed { .. } => REACTOR_ROBOT_COMMAND_NOT_ALLOWED,
        CommandError::Core(_) => REACTOR_ROBOT_CORE_ERROR,
    };
    (status, error.to_string())
}

/// The commands `operator` may send with [`reactor_operator_send_command`],
/// as the model's `joined` lists them for its role, in that order, without
/// `join`.
///
/// Stores them in `*commands_json_out` as a JSON array of strings, for the
/// caller to release with [`reactor_robot_free_string`](crate::reactor_robot_free_string):
/// `[]` once the operator left its session.
///
/// # Errors
///
/// `REACTOR_ROBOT_INVALID_ARGUMENT` for a null `operator` or
/// `commands_json_out`. `*commands_json_out` is untouched on error.
///
/// # Safety
///
/// `operator` must be null or a live operator. `commands_json_out` and
/// `error_out` must be null or writable.
#[no_mangle]
pub unsafe extern "C" fn reactor_operator_commands(
    operator: *mut ReactorOperator,
    commands_json_out: *mut *mut c_char,
    error_out: *mut *mut c_char,
) -> c_int {
    let result = (|| {
        let operator = operator
            .as_ref()
            .ok_or_else(|| invalid("operator is null"))?;
        if commands_json_out.is_null() {
            return Err(invalid("commands_json_out is null"));
        }
        let commands = serde_json::Value::from(operator.operator.commands());
        *commands_json_out = c_string(&commands.to_string()).into_raw();
        Ok(())
    })();
    match result {
        Ok(()) => REACTOR_ROBOT_OK,
        Err(failure) => fail(error_out, failure),
    }
}

/// Send the command `command`, with `data_json`, to the model of `operator`'s
/// session, and wait for its reply.
///
/// `data_json` is null, for an empty object, or a JSON object. Only the
/// commands [`reactor_operator_commands`] lists are sent, and never `join`:
/// the operator keeps its role for the whole connection.
///
/// When `reply_json_out` is not null, stores there the model's reply, the JSON
/// message `{"type": ..., "data": ...}` it answered with, for the caller to
/// release with [`reactor_robot_free_string`](crate::reactor_robot_free_string); or null
/// when the model took the command and answered with no message, as a
/// generated `set_<field>` does.
///
/// # Errors
///
/// `REACTOR_ROBOT_INVALID_ARGUMENT` for a null `operator` or `command`, or a
/// `data_json` that is not a JSON object. `REACTOR_ROBOT_COMMAND_NOT_ALLOWED`
/// for a command the operator's role may not send: nothing was sent.
/// `REACTOR_ROBOT_NOT_CONNECTED` once the operator left its session.
/// `REACTOR_ROBOT_CORE_ERROR` when the request failed or the model refused the
/// command; the message names the model's error code. `*reply_json_out` is
/// untouched on error.
///
/// # Safety
///
/// `operator` must be null or a live operator. `command` and `data_json` must
/// be null or NUL-terminated strings. `reply_json_out` and `error_out` must be
/// null or writable. Must not be called from a thread of this library's async
/// runtime, nor from inside a callback of this library.
#[no_mangle]
pub unsafe extern "C" fn reactor_operator_send_command(
    operator: *mut ReactorOperator,
    command: *const c_char,
    data_json: *const c_char,
    reply_json_out: *mut *mut c_char,
    error_out: *mut *mut c_char,
) -> c_int {
    let result = (|| {
        let operator = operator
            .as_ref()
            .ok_or_else(|| invalid("operator is null"))?;
        let command = required_str(command, "command")?;
        let data = if data_json.is_null() {
            serde_json::json!({})
        } else {
            let raw = required_str(data_json, "data_json")?;
            let value: serde_json::Value = serde_json::from_str(raw)
                .map_err(|e| invalid(format!("command data is not JSON: {e}")))?;
            if !value.is_object() {
                return Err(invalid("command data must be a JSON object"));
            }
            value
        };
        runtime()
            .block_on(operator.operator.send_command(command, data))
            .map_err(command_failure)
    })();
    match result {
        Ok(reply) => {
            if !reply_json_out.is_null() {
                *reply_json_out = match reply {
                    Some(reply) => c_string(&reply.to_string()).into_raw(),
                    None => std::ptr::null_mut(),
                };
            }
            REACTOR_ROBOT_OK
        }
        Err(failure) => fail(error_out, failure),
    }
}

/// Leave the session and release an operator, and with it the right to call
/// back into the host. The session goes on. Every stream of
/// [`reactor_operator_episodes`] ends, its episode running closed with no
/// end; the streams and their episodes stay valid and must still be freed.
///
/// Returns 0 when no callback is running and none will start: only then may
/// the host release what its callback pointers refer to. Returns -1 when a
/// callback is still running and could not be waited for, because the host is
/// wedged inside it or because this was called from inside it; the operator is
/// still released, but the callback pointers must be kept alive. Null is
/// accepted and returns 0.
///
/// Blocks while a callback in flight returns, then while the operator leaves.
///
/// # Safety
///
/// `operator` must be null or a live operator, must not be in use on another
/// thread, and must not be used again. Must not be called from a thread of
/// this library's async runtime.
#[no_mangle]
pub unsafe extern "C" fn reactor_operator_destroy(operator: *mut ReactorOperator) -> c_int {
    if operator.is_null() {
        return 0;
    }
    let operator = Box::from_raw(operator);
    // The gate first: after this no callback starts, and those running are done
    // or given up on.
    let quiescence = operator.gate.retire();
    // Every episode stream ends: the episode running in each closes with no
    // end. Their ready callbacks have gates of their own.
    operator.operator.close_episodes();
    runtime().block_on(operator.operator.disconnect());
    stop_tasks(&operator.tasks);
    drop(operator);
    match quiescence {
        Quiescence::Complete => 0,
        Quiescence::Incomplete => -1,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_config_needs_a_session_and_refuses_unknown_keys() {
        let config =
            ConnectConfig::parse(r#"{"api_url": "http://x", "session_id": "s", "jwt": "t"}"#)
                .unwrap();
        assert_eq!(
            config.operator_config().unwrap(),
            OperatorConfig::new("http://x", "s")
        );
        assert_eq!(config.jwt.as_deref(), Some("t"));
        let config = ConnectConfig::parse(
            r#"{"api_url": "http://x", "session_id": "s", "frame_window_ms": 500}"#,
        )
        .unwrap();
        assert_eq!(config.operator_config().unwrap().frame_window_us, 500_000);
        let config = ConnectConfig::parse(
            r#"{"api_url": "http://x", "session_id": "s", "frame_window_ms": -1}"#,
        )
        .unwrap();
        assert!(config.operator_config().is_err());
        assert!(ConnectConfig::parse(r#"{"api_url": "http://x"}"#).is_err());
        assert!(
            ConnectConfig::parse(r#"{"api_url": "x", "session_id": "s", "model": "m"}"#).is_err()
        );
        assert!(ConnectConfig::parse("[]").is_err());
    }

    #[test]
    fn the_config_takes_a_role_and_defaults_to_operator() {
        let config = ConnectConfig::parse(r#"{"api_url": "http://x", "session_id": "s"}"#).unwrap();
        assert_eq!(
            config.operator_config().unwrap().role,
            reactor_robot::OPERATOR_ROLE
        );
        let config =
            ConnectConfig::parse(r#"{"api_url": "http://x", "session_id": "s", "role": "viewer"}"#)
                .unwrap();
        assert_eq!(config.operator_config().unwrap().role, "viewer");
        let error =
            ConnectConfig::parse(r#"{"api_url": "http://x", "session_id": "s", "role": ""}"#)
                .unwrap_err();
        assert!(error.contains("role must not be empty"), "{error}");
        // null reads as missing.
        let config =
            ConnectConfig::parse(r#"{"api_url": "http://x", "session_id": "s", "role": null}"#)
                .unwrap();
        assert_eq!(
            config.operator_config().unwrap().role,
            reactor_robot::OPERATOR_ROLE
        );
    }

    #[test]
    fn invalid_arguments_are_refused_with_a_message() {
        unsafe {
            let mut error: *mut c_char = std::ptr::null_mut();
            let status = reactor_operator_connect(c"{}".as_ptr(), std::ptr::null_mut(), &mut error);
            assert_eq!(status, REACTOR_ROBOT_INVALID_ARGUMENT);
            crate::reactor_robot_free_string(error);

            let mut operator: *mut ReactorOperator = std::ptr::null_mut();
            let mut error: *mut c_char = std::ptr::null_mut();
            let status = reactor_operator_connect(c"{}".as_ptr(), &mut operator, &mut error);
            assert_eq!(status, REACTOR_ROBOT_INVALID_ARGUMENT);
            assert!(operator.is_null());
            let message = std::ffi::CStr::from_ptr(error).to_str().unwrap().to_owned();
            assert!(message.contains("not valid"), "{message}");
            crate::reactor_robot_free_string(error);

            let status = reactor_operator_watch(
                std::ptr::null_mut(),
                c"[]".as_ptr(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
            );
            assert_eq!(status, REACTOR_ROBOT_INVALID_ARGUMENT);
            assert_eq!(
                reactor_operator_on_actions(std::ptr::null_mut(), None, std::ptr::null_mut()),
                REACTOR_ROBOT_INVALID_ARGUMENT
            );
            assert_eq!(
                reactor_operator_on_episode(std::ptr::null_mut(), None, std::ptr::null_mut()),
                REACTOR_ROBOT_INVALID_ARGUMENT
            );
            let mut id = 0u64;
            assert_eq!(
                reactor_operator_start_episode(
                    std::ptr::null_mut(),
                    std::ptr::null(),
                    &mut id,
                    std::ptr::null_mut()
                ),
                REACTOR_ROBOT_INVALID_ARGUMENT
            );
            assert_eq!(
                reactor_operator_end_episode(
                    std::ptr::null_mut(),
                    std::ptr::null(),
                    std::ptr::null_mut(),
                    std::ptr::null_mut()
                ),
                REACTOR_ROBOT_INVALID_ARGUMENT
            );
            assert_eq!(reactor_operator_destroy(std::ptr::null_mut()), 0);
        }
    }

    fn joined(frames: &[(&str, u8)], missing: &[&str]) -> JoinedActions {
        let message = serde_json::json!({"type": "actions", "data": {
            "step": 3, "capture_time_us": 1_000, "chunk": [[0.5, 1.5]], "dt_ms": 20.0,
            "names": ["j0", "j1"], "generate_ms": 1.0, "observation_age_ms": 2.0,
        }});
        let Some(Ok(reactor_robot::PolicyMessage::Actions(actions))) =
            reactor_robot::PolicyMessage::parse(&message)
        else {
            panic!("an actions message");
        };
        JoinedActions {
            actions,
            frames: frames
                .iter()
                .map(|(camera, pixel)| {
                    let frame = reactor_robot::ViewFrame {
                        width: 1,
                        height: 2,
                        data: vec![*pixel; 8].into(),
                        capture_time_us: Some(1_000),
                    };
                    (camera.to_string(), frame)
                })
                .collect(),
            missing: missing.iter().map(|m| m.to_string()).collect(),
        }
    }

    #[test]
    fn the_c_view_carries_the_actions_their_frames_and_the_cameras_missing() {
        let joined = joined(&[("wrist", 2), ("scene", 1)], &["elbow"]);
        let view = JoinedView::new(&joined);
        let raw = view.raw(&joined);
        unsafe {
            assert_eq!(raw.actions.step, 3);
            assert_eq!(raw.actions.capture_time_us, 1_000);
            assert_eq!(*raw.actions.chunk.add(1), 1.5);
            let frames = std::slice::from_raw_parts(raw.frames, raw.frame_count);
            let tracks: Vec<&str> = frames
                .iter()
                .map(|f| std::ffi::CStr::from_ptr(f.track).to_str().unwrap())
                .collect();
            assert_eq!(tracks, ["scene", "wrist"]);
            for (frame, pixel) in frames.iter().zip([1, 2]) {
                assert_eq!((frame.width, frame.height, frame.len), (1, 2, 8));
                assert_eq!(
                    std::slice::from_raw_parts(frame.data, frame.len),
                    [pixel; 8]
                );
                assert_eq!(frame.capture_time_us, 1_000);
            }
            let missing = std::slice::from_raw_parts(raw.missing, raw.missing_count);
            assert_eq!(
                std::ffi::CStr::from_ptr(missing[0]).to_str().unwrap(),
                "elbow"
            );
        }
    }

    #[test]
    fn an_episode_end_takes_a_known_outcome_and_a_reason_and_refuses_the_rest() {
        assert_eq!(EndConfig::parse("{}").unwrap(), EpisodeEnd::new());
        assert_eq!(
            EndConfig::parse(r#"{"result": "failure", "detail": "dropped it"}"#).unwrap(),
            EpisodeEnd::new()
                .with_result(EpisodeResult::Failure)
                .with_detail("dropped it")
        );
        assert_eq!(
            EndConfig::parse(r#"{"episode_id": 3}"#).unwrap(),
            EpisodeEnd::new().with_episode(3)
        );
        for raw in [
            r#"{"result": "reset"}"#,
            r#"{"episode_id": -1}"#,
            r#"{"episode_id": "3"}"#,
            r#"{"aborted": true}"#,
            r#"{"detail": 3}"#,
            "[]",
            "nope",
        ] {
            assert!(EndConfig::parse(raw).is_err(), "{raw}");
        }
    }

    #[test]
    fn a_boundary_is_handed_over_as_json_with_every_field() {
        let started = EpisodeMessage::parse(&serde_json::json!({"type": "episode_started",
            "data": {"episode_id": 2, "task": "pick the cube", "metadata": {"k": 1}}}))
        .unwrap()
        .unwrap();
        assert_eq!(
            boundary_json(&started),
            serde_json::json!({"type": "episode_started", "episode_id": 2,
                "task": "pick the cube", "seed": null, "metadata": {"k": 1}})
        );
        let ended = EpisodeMessage::parse(&serde_json::json!({"type": "episode_ended",
            "data": {"episode_id": 2, "result": "failure", "reason": "end_episode",
                "steps": 4, "duration_ms": 10.5}}))
        .unwrap()
        .unwrap();
        assert_eq!(
            boundary_json(&ended),
            serde_json::json!({"type": "episode_ended", "episode_id": 2, "result": "failure",
                "reason": "end_episode", "detail": null, "steps": 4, "duration_ms": 10.5})
        );
    }

    #[test]
    fn no_frames_and_nothing_missing_are_null_with_a_count_of_zero() {
        let joined = joined(&[], &[]);
        let view = JoinedView::new(&joined);
        let raw = view.raw(&joined);
        assert!(raw.frames.is_null());
        assert_eq!(raw.frame_count, 0);
        assert!(raw.missing.is_null());
        assert_eq!(raw.missing_count, 0);
    }
}
