//! The operator's C ABI: an [`Operator`] joined to a robot's running session,
//! and the outputs it watches.
//!
//! A [`ReactorOperator`] comes from [`reactor_operator_connect`] and is
//! released with [`reactor_operator_destroy`]. Its calls return the same
//! `REACTOR_ROBOT_*` statuses as the robot's, and store a message in
//! `error_out` the same way.
//!
//! The frames its transport decodes on the watched outputs feed the operator,
//! so each step's actions reach the callback set with
//! [`reactor_operator_on_actions`] joined to the frames of the capture the step
//! observed. That callback runs on one thread of the SDK, never the caller's,
//! one call at a time; its pointer and its `user_data` stay callable until
//! [`reactor_operator_destroy`] returns 0, and are never called after, through
//! the same [`CallbackGate`] as the robot's.

use std::ffi::CString;
use std::os::raw::{c_char, c_int, c_void};
use std::sync::{Arc, Mutex, OnceLock, Weak};

use futures::channel::mpsc::UnboundedReceiver;
use futures::StreamExt;
use reactor_core::http::StaticAuth;
use reactor_core::peer::PeerEvent;
use reactor_core::reactor::ReactorDeps;
use reactor_core::runtime::TokioPlatform;
use reactor_robot::{JoinedActions, Operator, OperatorConfig, OperatorError};

use crate::callbacks::{CallbackGate, Quiescence};
use crate::http::ReqwestHttpClient;
use crate::peer::{self, ReactorWebRtcPeerTransport};
use crate::robot::{
    fail, invalid, required_str, stop_tasks, ActionsView, Failure, ReactorRobotActions,
    REACTOR_ROBOT_CORE_ERROR, REACTOR_ROBOT_INVALID_ARGUMENT, REACTOR_ROBOT_NOT_CONNECTED,
    REACTOR_ROBOT_OK, REACTOR_ROBOT_UNKNOWN_TRACK,
};
use crate::{runtime, spawn_tracked, TaskSet};

/// An operator joined to a robot's session.
pub struct ReactorOperator {
    operator: Arc<Operator>,
    /// Guards the actions callback. Retired by [`reactor_operator_destroy`].
    gate: Arc<CallbackGate>,
    /// The peer-event pump, the ICE flush, the heartbeat and the client-stats
    /// reporter, stopped by [`reactor_operator_destroy`].
    tasks: TaskSet,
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
}

/// A frame of a watched camera's view, as [`ReactorOperatorActions`] carries
/// it.
///
/// Borrowed for the duration of the callback: every pointer in it is invalid
/// once the callback returns, so copy what you keep.
#[repr(C)]
pub struct ReactorViewFrame {
    /// The camera's name, NUL-terminated.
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
    /// The stamp of the capture the frame shows: the actions'
    /// `capture_time_us`.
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

/// The callback joined actions are handed to.
pub type ReactorOperatorOnActionsFn =
    unsafe extern "C" fn(*const ReactorOperatorActions, *mut c_void);

/// The C view of joined actions, with the storage its pointers point into.
struct JoinedView {
    actions: ActionsView,
    tracks: Vec<CString>,
    frames: Vec<ReactorViewFrame>,
    missing: (Vec<CString>, Vec<*const c_char>),
}

fn c_string(s: &str) -> CString {
    CString::new(s.replace('\0', "")).unwrap_or_default()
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
        serde_json::from_value(value).map_err(|e| format!("operator config is not valid: {e}"))
    }

    fn operator_config(&self) -> Result<OperatorConfig, String> {
        let config = OperatorConfig::new(&self.api_url, &self.session_id).with_local(self.local);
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
/// release with [`reactor_free_string`](crate::reactor_free_string).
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

/// Leave the session and release an operator, and with it the right to call
/// back into the host. The session goes on.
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
    fn invalid_arguments_are_refused_with_a_message() {
        unsafe {
            let mut error: *mut c_char = std::ptr::null_mut();
            let status = reactor_operator_connect(c"{}".as_ptr(), std::ptr::null_mut(), &mut error);
            assert_eq!(status, REACTOR_ROBOT_INVALID_ARGUMENT);
            crate::reactor_free_string(error);

            let mut operator: *mut ReactorOperator = std::ptr::null_mut();
            let mut error: *mut c_char = std::ptr::null_mut();
            let status = reactor_operator_connect(c"{}".as_ptr(), &mut operator, &mut error);
            assert_eq!(status, REACTOR_ROBOT_INVALID_ARGUMENT);
            assert!(operator.is_null());
            let message = std::ffi::CStr::from_ptr(error).to_str().unwrap().to_owned();
            assert!(message.contains("not valid"), "{message}");
            crate::reactor_free_string(error);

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
                        data: vec![*pixel; 8],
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
