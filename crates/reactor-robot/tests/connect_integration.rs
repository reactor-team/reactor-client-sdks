//! A [`Robot`] connecting to an echo-style model served by a local runtime.
//!
//! The runtime is played in-process: [`LocalRuntime`] answers the local HTTP
//! API and the WebRTC signaling, and [`EchoTransport`] stands in for the
//! peer connection, answering the control channel as the runtime does. Like
//! the runtime, it starts every output paused and sends media on an output
//! only once a client resumes it, so a robot that resumes nothing receives
//! nothing.

mod support;

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;

use futures::channel::mpsc;
use futures::StreamExt;
use prost::Message as _;
use reactor_core::error::CoreError;
use reactor_core::http::{HttpClient, HttpRequest, HttpResponse, Method, StaticAuth};
use reactor_core::peer::{PeerConnectionState, PeerEvent, PeerTransport, PreparedOffer};
use reactor_core::protocol::session::{TrackCapability, TrackDirection, TrackKind};
use reactor_core::protocol::webrtc::IceServer;
use reactor_core::protocol::wire::v1::common::{Error as WireError, MessageKind};
use reactor_core::protocol::wire::v1::control::{
    control_client_message, control_server_message, ControlClientMessage, ControlServerMessage,
};
use reactor_core::protocol::wire::v1::track::PublishTrackResponse;
use reactor_core::reactor::{ConnectOptions, Reactor, ReactorDeps, ReactorOptions};
use reactor_core::runtime::Platform;
use reactor_core::state::ReactorStatus;
use reactor_core::{BoxFut, SharedAuth, SharedHttp, SharedPeer, SharedPlatform};
use reactor_robot::{Robot, RobotConfig, RobotError};
use serde_json::json;

const API_URL: &str = "http://localhost:8080";
const MODEL: &str = "robot-echo";

/// The echo-style model's tracks: two cameras in, a picture and a sound out.
fn echo_tracks() -> serde_json::Value {
    json!([
        {"name": "main_video", "kind": "video", "direction": "recvonly"},
        {"name": "scene", "kind": "video", "direction": "sendonly"},
        {"name": "main_audio", "kind": "audio", "direction": "recvonly"},
        {"name": "wrist", "kind": "video", "direction": "sendonly"},
    ])
}

/// A local runtime's HTTP API and signaling, serving one session.
struct LocalRuntime {
    /// The mode the runtime reports it started the session in, if any.
    generation: Option<&'static str>,
    requests: Mutex<Vec<(Method, String)>>,
}

impl LocalRuntime {
    fn new() -> Self {
        Self {
            generation: None,
            requests: Mutex::default(),
        }
    }

    fn saw(&self, method: Method, path: &str) -> bool {
        let url = format!("{API_URL}{path}");
        self.requests
            .lock()
            .unwrap()
            .iter()
            .any(|(m, u)| *m == method && *u == url)
    }
}

#[reactor_core::async_trait]
impl HttpClient for LocalRuntime {
    async fn request(&self, req: HttpRequest) -> Result<HttpResponse, CoreError> {
        self.requests
            .lock()
            .unwrap()
            .push((req.method, req.url.clone()));
        let ok = |body: serde_json::Value| {
            Ok(HttpResponse {
                status: 200,
                headers: vec![],
                body: body.to_string().into_bytes(),
            })
        };
        let path = req.url.strip_prefix(API_URL).unwrap_or(&req.url);
        let transport = "/sessions/sess_1/transport/webrtc";
        match (req.method, path) {
            (Method::Post, "/start_session") => {
                let mut session = json!({
                    "session_id": "sess_1",
                    "state": "ACTIVE",
                    "selected_transport": {"protocol": "webrtc", "version": "1.0"},
                    "capabilities": {"protocol_version": "1.0", "tracks": echo_tracks()},
                });
                if let Some(mode) = self.generation {
                    session["generation"] = json!(mode);
                }
                ok(session)
            }
            (Method::Post, "/stop_session") => ok(json!({})),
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

/// The peer connection to the runtime, with the runtime's end of the control
/// channel.
struct EchoTransport {
    events: mpsc::UnboundedSender<PeerEvent>,
    client: Mutex<Weak<Reactor>>,
    /// The tracks the offer carried, in its directions.
    offered: Mutex<Option<Vec<TrackCapability>>>,
    /// Each track published, with the client's status when it was.
    published: Mutex<Vec<(String, ReactorStatus)>>,
    /// Each output resumed.
    resumed: Mutex<Vec<String>>,
    /// Each transceiver the client turned on.
    activated: Mutex<Vec<String>>,
    /// Output tracks that reached the client.
    media_received: AtomicUsize,
    /// Tracks whose next publish the runtime refuses, once each.
    fail_publish_once: Mutex<Vec<String>>,
}

impl EchoTransport {
    fn new(events: mpsc::UnboundedSender<PeerEvent>) -> Self {
        Self {
            events,
            client: Mutex::default(),
            offered: Mutex::default(),
            published: Mutex::default(),
            resumed: Mutex::default(),
            activated: Mutex::default(),
            media_received: AtomicUsize::new(0),
            fail_publish_once: Mutex::default(),
        }
    }

    fn is_input(&self, name: &str) -> bool {
        self.offered
            .lock()
            .unwrap()
            .iter()
            .flatten()
            .any(|t| t.name == name && t.direction == TrackDirection::Sendonly)
    }

    fn published(&self) -> Vec<String> {
        let published = self.published.lock().unwrap();
        for (name, status) in published.iter() {
            assert_eq!(
                *status,
                ReactorStatus::Ready,
                "{name} published before ready"
            );
        }
        published.iter().map(|(name, _)| name.clone()).collect()
    }

    fn reply(&self, request_id: &str, payload: control_server_message::Payload) {
        let message = ControlServerMessage {
            request_id: request_id.to_string(),
            kind: MessageKind::Response as i32,
            payload: Some(payload),
        };
        let _ = self
            .events
            .unbounded_send(PeerEvent::ControlChannelMessage(message.encode_to_vec()));
    }
}

#[reactor_core::async_trait]
impl PeerTransport for EchoTransport {
    async fn prepare(
        &self,
        _: &[IceServer],
        tracks: &[TrackCapability],
    ) -> Result<PreparedOffer, CoreError> {
        *self.offered.lock().unwrap() = Some(tracks.to_vec());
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
        support::answer_join(&self.events, payload);
        Ok(())
    }

    fn send_control(&self, payload: &[u8]) -> Result<(), CoreError> {
        if support::answer_schema(&self.events, payload) {
            return Ok(());
        }
        let message = ControlClientMessage::decode(payload).expect("a control message");
        match message.payload {
            Some(control_client_message::Payload::PublishTrack(publish)) => {
                let status = self
                    .client
                    .lock()
                    .unwrap()
                    .upgrade()
                    .map(|client| client.status())
                    .unwrap_or_default();
                let refused = {
                    let mut failing = self.fail_publish_once.lock().unwrap();
                    let at = failing.iter().position(|t| *t == publish.name);
                    at.map(|at| failing.remove(at)).is_some()
                };
                let reply = if refused {
                    control_server_message::Payload::Error(WireError {
                        code: "publish_failed".into(),
                        message: format!("refused to publish {}", publish.name),
                        ..Default::default()
                    })
                } else if self.is_input(&publish.name) {
                    self.published
                        .lock()
                        .unwrap()
                        .push((publish.name.clone(), status));
                    control_server_message::Payload::PublishTrack(PublishTrackResponse {
                        name: publish.name,
                    })
                } else {
                    control_server_message::Payload::Error(WireError {
                        code: "unknown_track".into(),
                        message: format!("no input track {}", publish.name),
                        ..Default::default()
                    })
                };
                self.reply(&message.request_id, reply);
            }
            Some(control_client_message::Payload::ResumeTrack(resume)) => {
                // The runtime starts sending on an output once it is resumed.
                self.resumed.lock().unwrap().push(resume.name.clone());
                self.media_received.fetch_add(1, Ordering::SeqCst);
                let _ = self.events.unbounded_send(PeerEvent::TrackReceived {
                    name: Some(resume.name),
                    mid: None,
                });
            }
            _ => {}
        }
        Ok(())
    }

    async fn set_track_direction(&self, name: &str, active: bool) -> Result<(), CoreError> {
        if active {
            self.activated.lock().unwrap().push(name.to_string());
        }
        Ok(())
    }

    async fn close(&self) -> Result<(), CoreError> {
        Ok(())
    }
}

struct TokioPlatform;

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

/// The host's side of a connection: its transport, and the dependencies of a
/// client on it.
struct Host {
    runtime: Arc<LocalRuntime>,
    transport: Arc<EchoTransport>,
    events: Option<mpsc::UnboundedReceiver<PeerEvent>>,
}

impl Host {
    fn new(runtime: LocalRuntime) -> Self {
        let (tx, rx) = mpsc::unbounded();
        Self {
            runtime: Arc::new(runtime),
            transport: Arc::new(EchoTransport::new(tx)),
            events: Some(rx),
        }
    }

    fn deps(&self) -> ReactorDeps {
        ReactorDeps {
            http: self.runtime.clone() as SharedHttp,
            auth: Arc::new(StaticAuth(None)) as SharedAuth,
            platform: Arc::new(TokioPlatform) as SharedPlatform,
            peer: self.transport.clone() as SharedPeer,
        }
    }

    /// Feeds the transport's events to `client`, as a host does.
    fn wire(&mut self, client: &Arc<Reactor>) {
        *self.transport.client.lock().unwrap() = Arc::downgrade(client);
        let mut events = self.events.take().expect("wired once");
        let client = client.clone();
        tokio::spawn(async move {
            while let Some(event) = events.next().await {
                client.handle_peer_event(event).await;
            }
        });
    }

    fn robot(&mut self, config: RobotConfig) -> Arc<Robot> {
        let robot = Arc::new(Robot::new(self.deps(), config.with_local(true)));
        self.wire(robot.reactor());
        robot
    }
}

async fn connect(robot: &Arc<Robot>) -> Result<(), RobotError> {
    tokio::time::timeout(Duration::from_secs(5), robot.connect())
        .await
        .expect("connect() must not hang")
}

/// Long enough for anything the runtime sends to reach the client.
async fn settle() {
    tokio::time::sleep(Duration::from_millis(100)).await;
}

#[tokio::test]
async fn a_robot_connects_publishes_its_cameras_and_receives_no_media() {
    let mut host = Host::new(LocalRuntime::new());
    let robot = host.robot(RobotConfig::new(API_URL, MODEL));

    connect(&robot).await.unwrap();
    settle().await;

    assert_eq!(robot.reactor().status(), ReactorStatus::Ready);
    assert_eq!(robot.session_id().as_deref(), Some("sess_1"));
    assert!(host.runtime.saw(Method::Post, "/start_session"));

    // Every track of the model is offered in its own direction: the cameras
    // sendonly, the outputs recvonly.
    let offered = host.transport.offered.lock().unwrap().clone().unwrap();
    let directions: Vec<_> = offered
        .iter()
        .map(|t| (t.name.as_str(), t.kind, t.direction))
        .collect();
    assert_eq!(
        directions,
        [
            ("main_video", TrackKind::Video, TrackDirection::Recvonly),
            ("scene", TrackKind::Video, TrackDirection::Sendonly),
            ("main_audio", TrackKind::Audio, TrackDirection::Recvonly),
            ("wrist", TrackKind::Video, TrackDirection::Sendonly),
        ]
    );

    // Both cameras published, once the session was ready.
    assert_eq!(host.transport.published(), ["scene", "wrist"]);
    assert_eq!(robot.cameras(), ["scene", "wrist"]);

    // No output resumed, no transceiver turned on, no media in.
    assert!(host.transport.resumed.lock().unwrap().is_empty());
    assert!(host.transport.activated.lock().unwrap().is_empty());
    assert_eq!(host.transport.media_received.load(Ordering::SeqCst), 0);
    assert!(robot.reactor().paused_tracks().is_empty());

    robot.disconnect().await;
    assert_eq!(robot.reactor().status(), ReactorStatus::Disconnected);
    assert!(host.runtime.saw(Method::Post, "/stop_session"));
    assert!(robot.cameras().is_empty());
}

#[tokio::test]
async fn a_publish_that_fails_after_another_camera_ends_the_session_and_connects_again() {
    let mut host = Host::new(LocalRuntime::new());
    let robot = host.robot(RobotConfig::new(API_URL, MODEL));
    host.transport
        .fail_publish_once
        .lock()
        .unwrap()
        .push("wrist".into());

    assert!(matches!(connect(&robot).await, Err(RobotError::Core(_))));
    assert_eq!(host.transport.published(), ["scene"], "scene went first");
    assert!(robot.cameras().is_empty());
    assert_eq!(robot.reactor().status(), ReactorStatus::Disconnected);
    assert!(host.runtime.saw(Method::Post, "/stop_session"));

    connect(&robot).await.unwrap();
    assert_eq!(robot.cameras(), ["scene", "wrist"]);
    robot.disconnect().await;
}

/// The same runtime does send media to a client that resumes its outputs, so
/// the robot's silence is its own doing.
#[tokio::test]
async fn a_client_that_resumes_its_outputs_receives_media() {
    let mut host = Host::new(LocalRuntime::new());
    let mut options = ReactorOptions::new(API_URL, MODEL);
    options.local = true;
    let client = Arc::new(Reactor::new(host.deps(), options));
    host.wire(&client);

    tokio::time::timeout(
        Duration::from_secs(5),
        client.connect(ConnectOptions::default()),
    )
    .await
    .unwrap()
    .unwrap();
    settle().await;

    assert_eq!(
        *host.transport.resumed.lock().unwrap(),
        ["main_video", "main_audio"]
    );
    assert_eq!(host.transport.media_received.load(Ordering::SeqCst), 2);
    client.disconnect(false).await.unwrap();
}

#[tokio::test]
async fn a_robot_publishes_only_the_cameras_it_names() {
    let mut host = Host::new(LocalRuntime::new());
    let robot = host.robot(RobotConfig::new(API_URL, MODEL).with_cameras(["wrist"]));

    connect(&robot).await.unwrap();
    settle().await;

    assert_eq!(host.transport.published(), ["wrist"]);
    assert_eq!(robot.cameras(), ["wrist"]);
    assert_eq!(host.transport.media_received.load(Ordering::SeqCst), 0);
    robot.disconnect().await;
}

#[tokio::test]
async fn a_camera_the_model_does_not_have_fails_the_connect_and_ends_the_session() {
    let mut host = Host::new(LocalRuntime::new());
    let robot = host.robot(RobotConfig::new(API_URL, MODEL).with_cameras(["scene", "elbow"]));

    match connect(&robot).await {
        Err(RobotError::UnknownCamera { camera, available }) => {
            assert_eq!(camera, "elbow");
            assert_eq!(available, ["scene", "wrist"]);
        }
        other => panic!("expected UnknownCamera, got {other:?}"),
    }

    assert!(host.transport.published().is_empty());
    assert!(robot.cameras().is_empty());
    assert_eq!(robot.reactor().status(), ReactorStatus::Disconnected);
    assert!(host.runtime.saw(Method::Post, "/stop_session"));
}

#[tokio::test]
async fn a_session_the_runtime_started_stepped_is_refused() {
    let mut host = Host::new(LocalRuntime {
        generation: Some("stepped"),
        ..LocalRuntime::new()
    });
    let robot = host.robot(RobotConfig::new(API_URL, MODEL));

    match connect(&robot).await {
        Err(RobotError::Core(CoreError::GenerationModeMismatch { .. })) => {}
        other => panic!("expected GenerationModeMismatch, got {other:?}"),
    }
    assert!(host.transport.offered.lock().unwrap().is_none());
    assert!(host.transport.published().is_empty());
    assert_eq!(robot.reactor().status(), ReactorStatus::Disconnected);
}
