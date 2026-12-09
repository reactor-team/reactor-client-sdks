//! The in-process runtime the Operator's integration tests run against:
//! [`Runtime`] answers the HTTP API and the WebRTC signaling for one session,
//! and [`Connection`] stands in for the operator's peer connection. Like the
//! runtime, it starts every output paused and sends media on an output only
//! once the operator resumes it. [`Model`] plays the model: it emits the
//! robot's frames on each camera's view, with no stamp on them, and lists the
//! stamps of the frames it emitted in its `actions` and `robot_status`.
#![allow(dead_code, unused_imports)]

pub use std::collections::BTreeMap;
pub use std::sync::{Arc, Mutex, Weak};
pub use std::time::{Duration, Instant};

pub use futures::channel::mpsc;
pub use futures::StreamExt;
pub use prost::Message as _;
pub use reactor_core::error::CoreError;
pub use reactor_core::http::{HttpClient, HttpRequest, HttpResponse, Method, StaticAuth};
pub use reactor_core::peer::{PeerConnectionState, PeerEvent, PeerTransport, PreparedOffer};
pub use reactor_core::protocol::session::TrackCapability;
pub use reactor_core::protocol::webrtc::IceServer;
pub use reactor_core::protocol::wire::struct_convert::value_to_struct;
pub use reactor_core::protocol::wire::v1::common::MessageKind;
pub use reactor_core::protocol::wire::v1::control::{control_client_message, ControlClientMessage};
pub use reactor_core::protocol::wire::v1::data::{data_server_message, DataServerMessage};
pub use reactor_core::protocol::wire::v1::model::ModelMessage;
pub use reactor_core::reactor::{Reactor, ReactorDeps};
pub use reactor_core::runtime::Platform;
pub use reactor_core::{BoxFut, SharedAuth, SharedHttp, SharedPeer, SharedPlatform};
pub use reactor_robot::{JoinedActions, Operator, OperatorConfig};
pub use serde_json::{json, Value};

pub const API_URL: &str = "http://localhost:8080";
pub const SESSION: &str = "sess_1";

/// How many stamps of each view a message lists, as the runtime does.
pub const VIEW_STAMPS: usize = 64;

/// The model's tracks: two cameras in, each shown on its view, plus a picture
/// out.
pub fn tracks() -> Value {
    json!([
        {"name": "scene", "kind": "video", "direction": "sendonly"},
        {"name": "wrist", "kind": "video", "direction": "sendonly"},
        {"name": "main_video", "kind": "video", "direction": "recvonly"},
        {"name": "scene_view", "kind": "video", "direction": "recvonly"},
        {"name": "wrist_view", "kind": "video", "direction": "recvonly"},
    ])
}

/// The session, run in `generation` as the runtime reports it: `None`, as a
/// runtime from before the mode existed, for streamed.
pub fn session(generation: Option<&str>) -> Value {
    let mut session = json!({
        "session_id": SESSION,
        "state": "ACTIVE",
        "selected_transport": {"protocol": "webrtc", "version": "1.0"},
        "capabilities": {"protocol_version": "1.0", "tracks": tracks()},
    });
    if let Some(generation) = generation {
        session["generation"] = json!(generation);
    }
    session
}

/// A local runtime's HTTP API and signaling, serving one running session in
/// the generation mode it reports.
pub struct Runtime {
    pub generation: Option<&'static str>,
}

#[reactor_core::async_trait]
impl HttpClient for Runtime {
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
            (Method::Get, "/session") => ok(session(self.generation)),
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
                "runtime: no route for {:?} {}",
                req.method, req.url
            ))),
        }
    }
}

/// The operator's peer connection to the runtime.
pub struct Connection {
    pub events: mpsc::UnboundedSender<PeerEvent>,
    /// The outputs the runtime sends media on, once resumed.
    pub sending: Mutex<Vec<String>>,
    /// Outputs whose resume, or pause, the control channel refuses.
    pub fail_resume: Mutex<Vec<String>>,
    pub fail_pause: Mutex<Vec<String>>,
    /// Whether its data channel negotiated chunking.
    pub chunked: bool,
}

impl Connection {
    pub fn sends(&self, output: &str) -> bool {
        self.sending.lock().unwrap().iter().any(|o| o == output)
    }

    /// Sends `message` from the model, as the runtime broadcasts it.
    pub fn broadcast(&self, message: Value) {
        let encoded = DataServerMessage {
            request_id: String::new(),
            kind: MessageKind::Notification as i32,
            payload: Some(data_server_message::Payload::Message(ModelMessage {
                r#type: message["type"].as_str().unwrap().into(),
                data: value_to_struct(message["data"].clone()),
            })),
        }
        .encode_to_vec();
        self.events
            .unbounded_send(PeerEvent::DataChannelMessage(encoded))
            .unwrap();
    }
}

#[reactor_core::async_trait]
impl PeerTransport for Connection {
    /// Messages travel whole in-process; a test may still say the channel
    /// did not negotiate chunking, as an older transport does.
    fn data_channel_chunked(&self) -> bool {
        self.chunked
    }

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
        crate::support::answer_join(&self.events, payload);
        Ok(())
    }

    fn send_control(&self, payload: &[u8]) -> Result<(), CoreError> {
        let message = ControlClientMessage::decode(payload).expect("a control message");
        match message.payload {
            Some(control_client_message::Payload::ResumeTrack(resume))
                if self.fail_resume.lock().unwrap().contains(&resume.name) =>
            {
                return Err(CoreError::Peer(format!(
                    "refused to resume {}",
                    resume.name
                )));
            }
            Some(control_client_message::Payload::PauseTrack(pause))
                if self.fail_pause.lock().unwrap().contains(&pause.name) =>
            {
                return Err(CoreError::Peer(format!("refused to pause {}", pause.name)));
            }
            Some(control_client_message::Payload::ResumeTrack(resume)) => {
                let mut sending = self.sending.lock().unwrap();
                if !sending.contains(&resume.name) {
                    sending.push(resume.name.clone());
                    let _ = self.events.unbounded_send(PeerEvent::TrackReceived {
                        name: Some(resume.name),
                        mid: None,
                    });
                }
            }
            Some(control_client_message::Payload::PauseTrack(pause)) => {
                self.sending.lock().unwrap().retain(|n| *n != pause.name);
            }
            _ => {}
        }
        Ok(())
    }

    async fn set_track_direction(&self, _: &str, _: bool) -> Result<(), CoreError> {
        Ok(())
    }

    async fn close(&self) -> Result<(), CoreError> {
        Ok(())
    }
}

pub struct TokioPlatform;

impl Platform for TokioPlatform {
    fn sleep(&self, duration: Duration) -> BoxFut<'static, ()> {
        Box::pin(tokio::time::sleep(duration))
    }

    fn now_ms(&self) -> f64 {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs_f64()
            * 1000.0
    }
}

/// What the operator's callback received: the track and the stamp of each
/// frame, in the order it was called.
pub type Received = Arc<Mutex<Vec<(String, Option<i64>)>>>;

/// An operator joined to the running session, with its callback set.
pub async fn joined() -> (Operator, Arc<Connection>, Received) {
    joined_to(None).await
}

/// An operator joined to a session the runtime reports as run in
/// `generation`, with its callback set.
pub async fn joined_to(generation: Option<&'static str>) -> (Operator, Arc<Connection>, Received) {
    joined_over(generation, true).await
}

/// [`joined_to`], over a data channel that negotiated chunking or not.
pub async fn joined_over(
    generation: Option<&'static str>,
    chunked: bool,
) -> (Operator, Arc<Connection>, Received) {
    let (tx, mut rx) = mpsc::unbounded();
    let connection = Arc::new(Connection {
        events: tx,
        sending: Mutex::default(),
        fail_resume: Mutex::default(),
        fail_pause: Mutex::default(),
        chunked,
    });
    let deps = ReactorDeps {
        http: Arc::new(Runtime { generation }) as SharedHttp,
        auth: Arc::new(StaticAuth(None)) as SharedAuth,
        platform: Arc::new(TokioPlatform) as SharedPlatform,
        peer: connection.clone() as SharedPeer,
    };
    let operator = Operator::new(deps, OperatorConfig::new(API_URL, SESSION).with_local(true));
    let client: Weak<Reactor> = Arc::downgrade(operator.reactor());
    tokio::spawn(async move {
        while let Some(event) = rx.next().await {
            let Some(client) = client.upgrade() else {
                break;
            };
            client.handle_peer_event(event).await;
        }
    });
    let received: Received = Arc::default();
    let sink = received.clone();
    operator.on_frame(move |track, frame| {
        assert_eq!(*frame.data, [7; 12], "the pixels pass through untouched");
        sink.lock()
            .unwrap()
            .push((track.to_string(), frame.capture_time_us));
    });
    tokio::time::timeout(Duration::from_secs(5), operator.connect())
        .await
        .expect("connect() must not hang")
        .unwrap();
    (operator, connection, received)
}

/// The model's side: the frames it emitted on each view, and those on their
/// way to the operator.
#[derive(Default)]
pub struct Model {
    /// The stamp of every frame emitted on each camera's view, by camera.
    pub emitted: BTreeMap<&'static str, Vec<i64>>,
    /// Frames emitted on a view the operator watches and not delivered yet,
    /// oldest first.
    pub in_flight: Vec<(&'static str, i64)>,
}

impl Model {
    /// Emits a frame of `camera`, stamped `stamp`, on its view.
    pub fn emit(&mut self, connection: &Connection, camera: &'static str, stamp: i64) {
        self.emitted.entry(camera).or_default().push(stamp);
        if connection.sends(&format!("{camera}_view")) {
            self.in_flight.push((camera, stamp));
        }
    }

    /// Delivers the oldest `count` frames in flight to the operator. Returns
    /// their stamps.
    pub fn arrive(&mut self, operator: &Operator, count: usize) -> Vec<i64> {
        self.in_flight
            .drain(..count)
            .map(|(camera, stamp)| {
                operator.receive_frame(&format!("{camera}_view"), 2, 2, vec![7; 12]);
                stamp
            })
            .collect()
    }

    /// The view stamps every message carries.
    pub fn view_stamps(&self) -> (Value, Value) {
        let mut emitted = serde_json::Map::new();
        let mut stamps = serde_json::Map::new();
        for camera in ["scene", "wrist"] {
            let all = self.emitted.get(camera).cloned().unwrap_or_default();
            emitted.insert(camera.into(), json!(all.len()));
            stamps.insert(
                camera.into(),
                json!(all[all.len().saturating_sub(VIEW_STAMPS)..]),
            );
        }
        (Value::Object(emitted), Value::Object(stamps))
    }

    pub fn actions(&self, step: u64, capture_time_us: i64) -> Value {
        let (emitted, stamps) = self.view_stamps();
        json!({"type": "actions", "data": {
            "step": step,
            "capture_time_us": capture_time_us,
            "chunk": [[0.0]],
            "dt_ms": 20.0,
            "names": null,
            "generate_ms": 1.0,
            "observation_age_ms": 2.0,
            "view_emitted": emitted,
            "view_stamps": stamps,
        }})
    }

    pub fn status(&self) -> Value {
        let (emitted, stamps) = self.view_stamps();
        json!({"type": "robot_status", "data": {
            "steps": 0,
            "view_emitted": emitted,
            "view_stamps": stamps,
        }})
    }
}

/// Long enough for a message to reach the operator.
pub async fn settle() {
    tokio::time::sleep(Duration::from_millis(50)).await;
}

/// Waits until the callback received `count` frames, or fails.
pub async fn wait_for(received: &Received, count: usize) -> Vec<(String, Option<i64>)> {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let now = received.lock().unwrap().clone();
        if now.len() >= count {
            return now;
        }
        assert!(
            Instant::now() < deadline,
            "got {} of {count} frames",
            now.len()
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

/// Stamp of the `n`-th frame of a camera, 30 frames a second.
pub fn stamp(camera_base: i64, n: i64) -> i64 {
    camera_base + n * 33_333
}
