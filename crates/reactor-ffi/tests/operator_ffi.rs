//! The operator's C ABI, called as a host calls it, against a runtime played
//! in-process.
//!
//! [`LocalRuntime`] answers the local HTTP API and the WebRTC signaling for one
//! running session, and [`RuntimeConnection`] stands in for the operator's peer
//! connection, sending the model's messages on the data channel. The operator
//! under test joins through `connect_operator_with_deps`, the core of
//! `reactor_operator_connect` with the transport left to the caller;
//! everything after that goes through the C entry points.

use std::os::raw::c_void;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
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
use reactor_core::protocol::wire::v1::common::MessageKind;
use reactor_core::protocol::wire::v1::data::{
    data_client_message, data_server_message, DataClientMessage, DataServerMessage,
};
use reactor_core::protocol::wire::v1::model::ModelMessage;
use reactor_core::reactor::ReactorDeps;
use reactor_core::runtime::TokioPlatform;
use reactor_core::{SharedAuth, SharedHttp, SharedPeer, SharedPlatform};
use reactor_ffi::operator::{
    connect_operator_with_deps, reactor_operator_on_actions, ReactorOperatorActions,
};
use reactor_ffi::{reactor_operator_destroy, ReactorOperator};
use reactor_robot::OperatorConfig;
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

/// The operator's peer connection to the runtime.
struct RuntimeConnection {
    events: mpsc::UnboundedSender<PeerEvent>,
}

impl RuntimeConnection {
    /// Sends `message` from the model, as the runtime broadcasts it.
    fn broadcast(&self, message: Value) {
        self.send(String::new(), MessageKind::Notification, message);
    }

    fn send(&self, request_id: String, kind: MessageKind, message: Value) {
        let encoded = DataServerMessage {
            request_id,
            kind: kind as i32,
            payload: Some(data_server_message::Payload::Message(ModelMessage {
                r#type: message["type"].as_str().unwrap().into(),
                data: value_to_struct(message["data"].clone()),
            })),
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
        // Answers the operator's `join` as a robot policy does.
        let message = DataClientMessage::decode(payload).expect("a data message");
        if let Some(data_client_message::Payload::Command(command)) = message.payload {
            let data = command.data.map(struct_to_value).unwrap_or(Value::Null);
            if command.r#type == "join" {
                let joined = json!({"type": "joined", "data": {
                    "role": data["role"],
                    "step": false,
                    "commands": ["join", "get_robot_status"],
                }});
                self.send(message.request_id, MessageKind::Response, joined);
            }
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
    let connection = Arc::new(RuntimeConnection { events: tx });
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
