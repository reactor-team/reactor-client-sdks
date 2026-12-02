//! The operator's C ABI: an [`Operator`] joined to a robot's running session,
//! and the outputs it watches.
//!
//! A [`ReactorOperator`] comes from [`reactor_operator_connect`] and is
//! released with [`reactor_operator_destroy`]. Its calls return the same
//! `REACTOR_ROBOT_*` statuses as the robot's, and store a message in
//! `error_out` the same way.

use std::ffi::CString;
use std::os::raw::{c_char, c_int};
use std::sync::{Arc, Mutex};

use futures::channel::mpsc::UnboundedReceiver;
use futures::StreamExt;
use reactor_core::http::StaticAuth;
use reactor_core::peer::PeerEvent;
use reactor_core::reactor::ReactorDeps;
use reactor_core::runtime::TokioPlatform;
use reactor_robot::{Operator, OperatorConfig, OperatorError};

use crate::http::ReqwestHttpClient;
use crate::peer::{self, ReactorWebRtcPeerTransport};
use crate::robot::{
    fail, invalid, required_str, stop_tasks, Failure, REACTOR_ROBOT_CORE_ERROR,
    REACTOR_ROBOT_NOT_CONNECTED, REACTOR_ROBOT_OK, REACTOR_ROBOT_UNKNOWN_TRACK,
};
use crate::{runtime, spawn_tracked, TaskSet};

/// An operator joined to a robot's session.
pub struct ReactorOperator {
    operator: Arc<Operator>,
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

    fn operator_config(&self) -> OperatorConfig {
        OperatorConfig::new(&self.api_url, &self.session_id).with_local(self.local)
    }
}

fn operator_failure(error: OperatorError) -> Failure {
    let status = match error {
        OperatorError::NotConnected => REACTOR_ROBOT_NOT_CONNECTED,
        OperatorError::UnknownTrack { .. } => REACTOR_ROBOT_UNKNOWN_TRACK,
        OperatorError::Core(_) => REACTOR_ROBOT_CORE_ERROR,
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

    let handle = Box::new(ReactorOperator { operator, tasks });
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
/// to a local runtime's HTTP API). An unknown key is refused.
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

    let (peer_tx, peer_rx) = futures::channel::mpsc::unbounded::<PeerEvent>();
    let peer = ReactorWebRtcPeerTransport::with_max_message_size(
        peer_tx,
        peer::default_adm_mode(),
        peer::DEFAULT_MAX_MESSAGE_SIZE,
    );
    let deps = ReactorDeps {
        http: Arc::new(ReqwestHttpClient::new(config.local)),
        auth: Arc::new(StaticAuth(config.jwt.clone())),
        platform: Arc::new(TokioPlatform::new()),
        peer: Arc::new(peer),
    };
    match connect_operator_with_deps(config.operator_config(), deps, peer_rx) {
        Ok(operator) => {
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

/// Leave the session and release an operator. The session goes on.
///
/// Returns 0. Null is accepted. Blocks while the operator leaves.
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
    runtime().block_on(operator.operator.disconnect());
    stop_tasks(&operator.tasks);
    drop(operator);
    0
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::robot::REACTOR_ROBOT_INVALID_ARGUMENT;

    #[test]
    fn the_config_needs_a_session_and_refuses_unknown_keys() {
        let config =
            ConnectConfig::parse(r#"{"api_url": "http://x", "session_id": "s", "jwt": "t"}"#)
                .unwrap();
        assert_eq!(
            config.operator_config(),
            OperatorConfig::new("http://x", "s")
        );
        assert_eq!(config.jwt.as_deref(), Some("t"));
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
            assert_eq!(reactor_operator_destroy(std::ptr::null_mut()), 0);
        }
    }
}
