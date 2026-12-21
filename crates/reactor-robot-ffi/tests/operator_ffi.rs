//! The operator's C ABI, called as a host calls it, against a runtime played
//! in-process.
//!
//! [`LocalRuntime`] answers the local HTTP API and the WebRTC signaling for one
//! running session, and [`RuntimeConnection`] stands in for the operator's peer
//! connection, sending the model's messages on the data channel. The operator
//! under test joins through `connect_operator_with_deps`, the core of
//! `reactor_operator_connect` with the transport left to the caller;
//! everything after that goes through the C entry points.

use std::ffi::{CStr, CString};
use std::os::raw::{c_char, c_void};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use futures::channel::mpsc;
use prost::Message as _;
use reactor_core::error::CoreError;
use reactor_core::http::{HttpClient, HttpRequest, HttpResponse, Method, StaticAuth};
use reactor_core::peer::{PeerConnectionState, PeerEvent, PeerTransport, PreparedOffer};
use reactor_core::protocol::session::TrackCapability;
use reactor_core::protocol::webrtc::IceServer;
use reactor_core::protocol::wire::struct_convert::{struct_to_value, value_to_struct};
use reactor_core::protocol::wire::v1::common::Error as WireError;
use reactor_core::protocol::wire::v1::common::MessageKind;
use reactor_core::protocol::wire::v1::data::{
    data_client_message, data_server_message, DataClientMessage, DataServerMessage,
};
use reactor_core::protocol::wire::v1::model::ModelMessage;
use reactor_core::reactor::ReactorDeps;
use reactor_core::runtime::TokioPlatform;
use reactor_core::{SharedAuth, SharedHttp, SharedPeer, SharedPlatform};
use reactor_robot::OperatorConfig;
use reactor_robot_ffi::operator::{
    connect_operator_with_deps, reactor_operator_on_actions, ReactorOperatorActions,
    ReactorViewFrame,
};
use reactor_robot_ffi::robot::{
    REACTOR_ROBOT_COMMAND_NOT_ALLOWED, REACTOR_ROBOT_CORE_ERROR, REACTOR_ROBOT_INVALID_ARGUMENT,
    REACTOR_ROBOT_OK,
};
use reactor_robot_ffi::{
    reactor_operator_commands, reactor_operator_destroy, reactor_operator_on_frame,
    reactor_operator_send_command, reactor_operator_watch, reactor_robot_free_string,
    ReactorOperator,
};
use serde_json::{json, Value};

const API_URL: &str = "http://localhost:8080";
const SESSION: &str = "sess_1";

/// A local runtime's HTTP API and signaling, serving one running session of a
/// model with one camera, `scene`, shown on its view.
struct LocalRuntime;

#[reactor_core::async_trait]
impl HttpClient for LocalRuntime {
    async fn request(&self, req: HttpRequest) -> Result<HttpResponse, CoreError> {
        let ok = |body: Value| {
            Ok(HttpResponse {
                status: 200,
                headers: vec![],
                body: body.to_string().into_bytes(),
            })
        };
        let path = req.url.strip_prefix(API_URL).unwrap_or(&req.url);
        let transport = format!("/sessions/{SESSION}/transport/webrtc");
        match (req.method, path) {
            (Method::Get, "/session") => ok(json!({
                "session_id": SESSION,
                "state": "ACTIVE",
                "selected_transport": {"protocol": "webrtc", "version": "1.0"},
                "capabilities": {"protocol_version": "1.0", "tracks": [
                    {"name": "scene", "kind": "video", "direction": "sendonly"},
                    {"name": "scene_view", "kind": "video", "direction": "recvonly"},
                ]},
            })),
            (Method::Get, p) if p == format!("{transport}/ice_servers") => {
                ok(json!({"ice_servers": []}))
            }
            (Method::Post, p) if p == format!("{transport}/connections") => {
                ok(json!({"connection_id": 1}))
            }
            (Method::Post, p) if p == format!("{transport}/connections/1/sdp_params") => {
                ok(json!({}))
            }
            (Method::Get, p) if p == format!("{transport}/connections/1/sdp_params") => {
                ok(json!({"sdp_answer": "answer"}))
            }
            (Method::Post, p) if p == format!("{transport}/connections/1/ice_candidates") => {
                ok(json!({}))
            }
            _ => Err(CoreError::Http(format!(
                "local runtime: no route for {:?} {}",
                req.method, req.url
            ))),
        }
    }
}

/// The commands the model's `joined` lists for every role.
const COMMANDS: [&str; 4] = ["join", "get_robot_status", "set_task", "home"];

/// The operator's peer connection to the runtime.
struct RuntimeConnection {
    events: mpsc::UnboundedSender<PeerEvent>,
    /// Every command the operator sent, in order.
    commands: Mutex<Vec<String>>,
}

impl RuntimeConnection {
    /// Sends `message` from the model, as the runtime broadcasts it.
    fn broadcast(&self, message: Value) {
        self.send(String::new(), MessageKind::Notification, message);
    }

    fn send(&self, request_id: String, kind: MessageKind, message: Value) {
        let payload = data_server_message::Payload::Message(ModelMessage {
            r#type: message["type"].as_str().unwrap().into(),
            data: value_to_struct(message["data"].clone()),
        });
        self.respond(request_id, kind, Some(payload));
    }

    fn respond(
        &self,
        request_id: String,
        kind: MessageKind,
        payload: Option<data_server_message::Payload>,
    ) {
        let encoded = DataServerMessage {
            request_id,
            kind: kind as i32,
            payload,
        }
        .encode_to_vec();
        // Once the operator is destroyed nobody reads this end any more.
        let _ = self
            .events
            .unbounded_send(PeerEvent::DataChannelMessage(encoded));
    }
}

#[reactor_core::async_trait]
impl PeerTransport for RuntimeConnection {
    async fn prepare(
        &self,
        _: &[IceServer],
        _: &[TrackCapability],
    ) -> Result<PreparedOffer, CoreError> {
        Ok(PreparedOffer {
            sdp_offer: "offer".into(),
            track_mapping: vec![],
        })
    }

    async fn set_remote_description(&self, _: &str) -> Result<(), CoreError> {
        for event in [
            PeerEvent::ConnectionStateChanged(PeerConnectionState::Connected),
            PeerEvent::DataChannelOpen,
            PeerEvent::ControlChannelOpen,
        ] {
            let _ = self.events.unbounded_send(event);
        }
        Ok(())
    }

    fn send_data(&self, payload: &[u8], _: bool) -> Result<(), CoreError> {
        // Answers the operator's commands as a robot policy does.
        let message = DataClientMessage::decode(payload).expect("a data message");
        let Some(data_client_message::Payload::Command(command)) = message.payload else {
            return Ok(());
        };
        self.commands.lock().unwrap().push(command.r#type.clone());
        let data = command.data.map(struct_to_value).unwrap_or(Value::Null);
        let id = message.request_id;
        match command.r#type.as_str() {
            "join" => {
                let joined = json!({"type": "joined", "data": {
                    "role": data["role"],
                    "step": false,
                    "commands": COMMANDS,
                }});
                self.send(id, MessageKind::Response, joined);
            }
            "get_robot_status" => {
                let status = json!({"type": "robot_status", "data": {"connections": 2}});
                self.send(id, MessageKind::Response, status);
            }
            // The model refuses to go home, as a handler raising CommandError does.
            "home" => {
                let refused = data_server_message::Payload::Error(WireError {
                    code: "not_homed".into(),
                    message: "the arm is not calibrated".into(),
                    ..Default::default()
                });
                self.respond(id, MessageKind::Response, Some(refused));
            }
            // A generated set_<field>: taken, and answered with no message.
            _ => self.respond(id, MessageKind::Response, None),
        }
        Ok(())
    }

    fn send_control(&self, _: &[u8]) -> Result<(), CoreError> {
        Ok(())
    }

    async fn set_track_direction(&self, _: &str, _: bool) -> Result<(), CoreError> {
        Ok(())
    }

    async fn close(&self) -> Result<(), CoreError> {
        Ok(())
    }
}

/// An operator joined to the running session.
fn joined() -> (*mut ReactorOperator, Arc<RuntimeConnection>) {
    let (tx, rx) = mpsc::unbounded();
    let connection = Arc::new(RuntimeConnection {
        events: tx,
        commands: Mutex::new(Vec::new()),
    });
    let deps = ReactorDeps {
        http: Arc::new(LocalRuntime) as SharedHttp,
        auth: Arc::new(StaticAuth(None)) as SharedAuth,
        platform: Arc::new(TokioPlatform::new()) as SharedPlatform,
        peer: connection.clone() as SharedPeer,
    };
    let config = OperatorConfig::new(API_URL, SESSION).with_local(true);
    let operator = connect_operator_with_deps(config, deps, rx)
        .map(Box::into_raw)
        .expect("the operator joins");
    (operator, connection)
}

fn actions(step: u64) -> Value {
    json!({"type": "actions", "data": {
        "step": step,
        "capture_time_us": 1_000_000 + step * 33_000,
        "chunk": [[0.5]],
        "dt_ms": 20.0,
        "names": null,
        "generate_ms": 4.0,
        "observation_age_ms": 6.0,
    }})
}

fn wait_for(what: &str, done: impl Fn() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(5);
    while !done() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        thread::sleep(Duration::from_millis(2));
    }
}

/// What the operator's callback saw.
#[derive(Default)]
struct Seen {
    /// Set while a call is inside the callback.
    inside: AtomicBool,
    /// Set by the test to let a blocked call return.
    release: AtomicBool,
    calls: AtomicUsize,
}

unsafe extern "C" fn blocking(_: *const ReactorOperatorActions, user_data: *mut c_void) {
    let seen = &*(user_data as *const Seen);
    seen.calls.fetch_add(1, Ordering::SeqCst);
    seen.inside.store(true, Ordering::SeqCst);
    while !seen.release.load(Ordering::SeqCst) {
        thread::sleep(Duration::from_millis(1));
    }
    seen.inside.store(false, Ordering::SeqCst);
}

#[test]
fn destroy_waits_for_the_callback_in_flight_and_none_runs_after() {
    let (operator, connection) = joined();
    let seen = Arc::new(Seen::default());
    unsafe {
        reactor_operator_on_actions(operator, Some(blocking), Arc::as_ptr(&seen) as *mut c_void);
    }
    connection.broadcast(actions(0));
    wait_for("the callback to be entered", || {
        seen.inside.load(Ordering::SeqCst)
    });

    let operator_addr = operator as usize;
    let returned = Arc::new(AtomicBool::new(false));
    let flag = returned.clone();
    let destroyer = thread::spawn(move || {
        let status = unsafe { reactor_operator_destroy(operator_addr as *mut ReactorOperator) };
        flag.store(true, Ordering::SeqCst);
        status
    });
    // More actions while destroy is waiting: none of them may start a call.
    connection.broadcast(actions(1));
    thread::sleep(Duration::from_millis(200));
    assert!(
        !returned.load(Ordering::SeqCst),
        "destroy returned while a callback was still running"
    );

    seen.release.store(true, Ordering::SeqCst);
    assert_eq!(destroyer.join().unwrap(), 0);
    assert!(!seen.inside.load(Ordering::SeqCst));
    assert_eq!(seen.calls.load(Ordering::SeqCst), 1);

    // After a 0, nothing calls back, whatever the transport still delivers.
    connection.broadcast(actions(2));
    thread::sleep(Duration::from_millis(100));
    assert_eq!(seen.calls.load(Ordering::SeqCst), 1);
}

/// Takes the string the library stored at `out`, as JSON, and releases it.
unsafe fn take_json(out: *mut c_char) -> Value {
    assert!(!out.is_null(), "the library stored no string");
    let text = CStr::from_ptr(out).to_str().unwrap().to_string();
    reactor_robot_free_string(out);
    serde_json::from_str(&text).expect("JSON")
}

/// Takes the error message the library stored at `out`, and releases it.
unsafe fn take_error(out: *mut c_char) -> String {
    assert!(!out.is_null(), "the library stored no error");
    let text = CStr::from_ptr(out).to_str().unwrap().to_string();
    reactor_robot_free_string(out);
    text
}

/// Sends `command` with `data` (a JSON object, or none) and returns the status,
/// the reply and the error message.
unsafe fn send(
    operator: *mut ReactorOperator,
    command: &str,
    data: Option<&str>,
) -> (i32, Option<Value>, Option<String>) {
    let command = CString::new(command).unwrap();
    let data = data.map(|d| CString::new(d).unwrap());
    let mut reply: *mut c_char = std::ptr::null_mut();
    let mut error: *mut c_char = std::ptr::null_mut();
    let status = reactor_operator_send_command(
        operator,
        command.as_ptr(),
        data.as_ref().map_or(std::ptr::null(), |d| d.as_ptr()),
        &mut reply,
        &mut error,
    );
    let reply = (!reply.is_null()).then(|| take_json(reply));
    let error = (!error.is_null()).then(|| take_error(error));
    (status, reply, error)
}

#[test]
fn an_operator_lists_the_commands_its_role_may_send() {
    let (operator, _connection) = joined();
    unsafe {
        let mut commands: *mut c_char = std::ptr::null_mut();
        let status = reactor_operator_commands(operator, &mut commands, std::ptr::null_mut());
        assert_eq!(status, REACTOR_ROBOT_OK);
        // All but `join`, which the operator sent to take its role.
        assert_eq!(take_json(commands), json!(COMMANDS[1..]));

        let mut error: *mut c_char = std::ptr::null_mut();
        let status = reactor_operator_commands(operator, std::ptr::null_mut(), &mut error);
        assert_eq!(status, REACTOR_ROBOT_INVALID_ARGUMENT);
        assert!(take_error(error).contains("commands_json_out"));
        assert_eq!(reactor_operator_destroy(operator), 0);
    }
}

#[test]
fn an_operator_sends_a_command_and_gets_the_reply_or_none() {
    let (operator, connection) = joined();
    unsafe {
        let (status, reply, error) = send(operator, "get_robot_status", None);
        assert_eq!((status, error), (REACTOR_ROBOT_OK, None));
        let reply = reply.expect("the model answered with a message");
        assert_eq!(reply["type"], "robot_status");
        assert_eq!(reply["data"]["connections"], 2.0);

        // A generated setter takes the field and answers with no message.
        let (status, reply, error) = send(operator, "set_task", Some(r#"{"task": "pick"}"#));
        assert_eq!((status, reply, error), (REACTOR_ROBOT_OK, None, None));

        // A refusal names the model's code.
        let (status, reply, error) = send(operator, "home", None);
        assert_eq!((status, reply), (REACTOR_ROBOT_CORE_ERROR, None));
        assert!(error.unwrap().contains("not_homed"));
        assert_eq!(reactor_operator_destroy(operator), 0);
    }
    assert_eq!(
        *connection.commands.lock().unwrap(),
        ["join", "get_robot_status", "set_task", "home"]
    );
}

#[test]
fn a_command_the_role_may_not_send_or_bad_data_never_leaves() {
    let (operator, connection) = joined();
    unsafe {
        for command in ["observe", "join"] {
            let (status, reply, error) = send(operator, command, None);
            assert_eq!((status, reply), (REACTOR_ROBOT_COMMAND_NOT_ALLOWED, None));
            assert!(error.unwrap().contains("operator"), "{command}");
        }
        for data in ["[1, 2]", "not json"] {
            let (status, _, error) = send(operator, "set_task", Some(data));
            assert_eq!(status, REACTOR_ROBOT_INVALID_ARGUMENT, "{data}");
            assert!(error.unwrap().contains("command data"), "{data}");
        }
        let mut error: *mut c_char = std::ptr::null_mut();
        let status = reactor_operator_send_command(
            operator,
            std::ptr::null(),
            std::ptr::null(),
            std::ptr::null_mut(),
            &mut error,
        );
        assert_eq!(status, REACTOR_ROBOT_INVALID_ARGUMENT);
        take_error(error);
        assert_eq!(reactor_operator_destroy(operator), 0);
    }
    assert_eq!(*connection.commands.lock().unwrap(), ["join"]);
}

/// A frame as the operator's frame callback saw it: track, size, first byte
/// and stamp.
type SeenFrame = (String, u32, u32, usize, u8, i64);

unsafe extern "C" fn record_frame(frame: *const ReactorViewFrame, user_data: *mut c_void) {
    let seen = &*(user_data as *const Mutex<Vec<SeenFrame>>);
    let frame = &*frame;
    let track = CStr::from_ptr(frame.track).to_str().unwrap().to_string();
    let first = *frame.data;
    seen.lock().unwrap().push((
        track,
        frame.width,
        frame.height,
        frame.len,
        first,
        frame.capture_time_us,
    ));
}

/// Watches `names` through the C ABI.
unsafe fn watch(operator: *mut ReactorOperator, names: &str) {
    let names = CString::new(names).unwrap();
    let mut watched: *mut c_char = std::ptr::null_mut();
    let status =
        reactor_operator_watch(operator, names.as_ptr(), &mut watched, std::ptr::null_mut());
    assert_eq!(status, REACTOR_ROBOT_OK);
    reactor_robot_free_string(watched);
}

#[test]
fn the_frame_callback_gets_each_watched_frame_with_its_camera_and_stamp() {
    let (operator, _connection) = joined();
    let seen: Arc<Mutex<Vec<SeenFrame>>> = Arc::default();
    unsafe {
        let status = reactor_operator_on_frame(
            operator,
            Some(record_frame),
            Arc::as_ptr(&seen) as *mut c_void,
        );
        assert_eq!(status, REACTOR_ROBOT_OK);
        watch(operator, r#"["scene"]"#);
        let inner = (*operator).operator();
        inner.receive_frame(
            "scene_view",
            2,
            1,
            vec![7; 8],
            br#"{"capture_time_us": 1000}"#,
        );
        // No stamp in its metadata: -1.
        inner.receive_frame("scene_view", 2, 1, vec![8; 8], b"");
        // Not watched: nothing.
        inner.receive_frame("main_video", 2, 1, vec![9; 8], b"");
        wait_for("the two frames", || seen.lock().unwrap().len() >= 2);
        thread::sleep(Duration::from_millis(50));
        assert_eq!(
            *seen.lock().unwrap(),
            [
                ("scene".to_string(), 2, 1, 8, 7, 1000),
                ("scene".to_string(), 2, 1, 8, 8, -1),
            ]
        );

        // Null stops delivery.
        assert_eq!(
            reactor_operator_on_frame(operator, None, std::ptr::null_mut()),
            REACTOR_ROBOT_OK
        );
        inner.receive_frame(
            "scene_view",
            2,
            1,
            vec![7; 8],
            br#"{"capture_time_us": 2000}"#,
        );
        thread::sleep(Duration::from_millis(50));
        assert_eq!(seen.lock().unwrap().len(), 2);
        assert_eq!(reactor_operator_destroy(operator), 0);
    }
}

#[test]
fn a_null_operator_is_refused_by_on_frame() {
    unsafe {
        assert_eq!(
            reactor_operator_on_frame(
                std::ptr::null_mut(),
                Some(record_frame),
                std::ptr::null_mut()
            ),
            REACTOR_ROBOT_INVALID_ARGUMENT
        );
    }
}
