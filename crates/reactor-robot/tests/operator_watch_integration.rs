//! An [`Operator`] joining the session a [`Robot`] started, and watching some
//! of the model's outputs.
//!
//! The runtime is played in-process: [`Runtime`] answers the HTTP API and the
//! WebRTC signaling for one session, and each client gets a [`Connection`]
//! that stands in for its peer connection and answers the control channel as
//! the runtime does. Like the runtime, it starts every output paused and sends
//! media on an output only once the client resumes it.

mod support;

use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;

use futures::channel::mpsc;
use futures::StreamExt;
use prost::Message as _;
use reactor_core::error::CoreError;
use reactor_core::http::{HttpClient, HttpRequest, HttpResponse, Method, StaticAuth};
use reactor_core::peer::{PeerConnectionState, PeerEvent, PeerTransport, PreparedOffer};
use reactor_core::protocol::session::TrackCapability;
use reactor_core::protocol::webrtc::IceServer;
use reactor_core::protocol::wire::v1::common::MessageKind;
use reactor_core::protocol::wire::v1::control::{
    control_client_message, control_server_message, ControlClientMessage, ControlServerMessage,
};
use reactor_core::protocol::wire::v1::track::PublishTrackResponse;
use reactor_core::reactor::{Reactor, ReactorDeps};
use reactor_core::runtime::Platform;
use reactor_core::state::ReactorStatus;
use reactor_core::{BoxFut, SharedAuth, SharedHttp, SharedPeer, SharedPlatform};
use reactor_robot::{Operator, OperatorConfig, OperatorError, Robot, RobotConfig};
use serde_json::json;

const API_URL: &str = "http://localhost:8080";
const MODEL: &str = "robot-echo";
const SESSION: &str = "sess_1";

/// The model's tracks: two cameras in, each shown on its view, plus a picture
/// and a sound out.
fn tracks() -> serde_json::Value {
    json!([
        {"name": "scene", "kind": "video", "direction": "sendonly"},
        {"name": "wrist", "kind": "video", "direction": "sendonly"},
        {"name": "main_video", "kind": "video", "direction": "recvonly"},
        {"name": "scene_view", "kind": "video", "direction": "recvonly"},
        {"name": "wrist_view", "kind": "video", "direction": "recvonly"},
        {"name": "main_audio", "kind": "audio", "direction": "recvonly"},
    ])
}

fn session() -> serde_json::Value {
    json!({
        "session_id": SESSION,
        "state": "ACTIVE",
        "selected_transport": {"protocol": "webrtc", "version": "1.0"},
        "capabilities": {"protocol_version": "1.0", "tracks": tracks()},
    })
}

/// The runtime's HTTP API and signaling, serving one session, local or behind
/// the coordinator.
#[derive(Default)]
struct Runtime {
    /// Each request, with its `Authorization` header.
    requests: Mutex<Vec<(Method, String, Option<String>)>>,
}

impl Runtime {
    fn saw(&self, method: Method, path: &str) -> bool {
        let url = format!("{API_URL}{path}");
        self.requests
            .lock()
            .unwrap()
            .iter()
            .any(|(m, u, _)| *m == method && *u == url)
    }

    fn authorization(&self, method: Method, path: &str) -> Option<String> {
        let url = format!("{API_URL}{path}");
        self.requests
            .lock()
            .unwrap()
            .iter()
            .find(|(m, u, _)| *m == method && *u == url)
            .and_then(|(_, _, auth)| auth.clone())
    }
}

#[reactor_core::async_trait]
impl HttpClient for Runtime {
    async fn request(&self, req: HttpRequest) -> Result<HttpResponse, CoreError> {
        let auth = req
            .headers
            .iter()
            .find(|(name, _)| name == "Authorization")
            .map(|(_, value)| value.clone());
        self.requests
            .lock()
            .unwrap()
            .push((req.method, req.url.clone(), auth));
        let ok = |body: serde_json::Value| {
            Ok(HttpResponse {
                status: 200,
                headers: vec![],
                body: body.to_string().into_bytes(),
            })
        };
        let path = req.url.strip_prefix(API_URL).unwrap_or(&req.url);
        let transport = format!("/sessions/{SESSION}/transport/webrtc");
        match (req.method, path) {
            (Method::Post, "/start_session") => ok(session()),
            (Method::Get, "/session") => ok(session()),
            (Method::Get, p) if p == format!("/sessions/{SESSION}") => ok(session()),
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
                "runtime: no route for {:?} {}",
                req.method, req.url
            ))),
        }
    }
}

/// One client's peer connection to the runtime, with the runtime's end of the
/// control channel.
struct Connection {
    events: mpsc::UnboundedSender<PeerEvent>,
    client: Mutex<Weak<Reactor>>,
    /// The tracks the offer carried.
    offered: Mutex<Option<Vec<TrackCapability>>>,
    /// The outputs the runtime sends media on to this client, in the order
    /// they were resumed.
    sending: Mutex<Vec<String>>,
    /// Each output paused.
    paused: Mutex<Vec<String>>,
    /// The transceivers the client turned on and not off again.
    active: Mutex<Vec<String>>,
    /// Outputs whose resume, or pause, the control channel refuses.
    fail_resume: Mutex<Vec<String>>,
    fail_pause: Mutex<Vec<String>>,
}

impl Connection {
    fn new(events: mpsc::UnboundedSender<PeerEvent>) -> Self {
        Self {
            events,
            client: Mutex::default(),
            offered: Mutex::default(),
            sending: Mutex::default(),
            paused: Mutex::default(),
            active: Mutex::default(),
            fail_resume: Mutex::default(),
            fail_pause: Mutex::default(),
        }
    }

    fn sending(&self) -> Vec<String> {
        self.sending.lock().unwrap().clone()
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
impl PeerTransport for Connection {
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
                assert!(self.client.lock().unwrap().upgrade().is_some());
                self.reply(
                    &message.request_id,
                    control_server_message::Payload::PublishTrack(PublishTrackResponse {
                        name: publish.name,
                    }),
                );
            }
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
                self.paused.lock().unwrap().push(pause.name);
            }
            _ => {}
        }
        Ok(())
    }

    async fn set_track_direction(&self, name: &str, active: bool) -> Result<(), CoreError> {
        let mut transceivers = self.active.lock().unwrap();
        transceivers.retain(|n| n != name);
        if active {
            transceivers.push(name.to_string());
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

/// One client's host: its connection to the runtime, and the dependencies of
/// a client on it.
struct Host {
    connection: Arc<Connection>,
    events: Option<mpsc::UnboundedReceiver<PeerEvent>>,
}

impl Host {
    fn new() -> Self {
        let (tx, rx) = mpsc::unbounded();
        Self {
            connection: Arc::new(Connection::new(tx)),
            events: Some(rx),
        }
    }

    fn deps(&self, runtime: &Arc<Runtime>, token: Option<&str>) -> ReactorDeps {
        ReactorDeps {
            http: runtime.clone() as SharedHttp,
            auth: Arc::new(StaticAuth(token.map(str::to_string))) as SharedAuth,
            platform: Arc::new(TokioPlatform) as SharedPlatform,
            peer: self.connection.clone() as SharedPeer,
        }
    }

    /// Feeds the connection's events to `client`, as a host does.
    fn wire(&mut self, client: &Arc<Reactor>) {
        *self.connection.client.lock().unwrap() = Arc::downgrade(client);
        let mut events = self.events.take().expect("wired once");
        let client = client.clone();
        tokio::spawn(async move {
            while let Some(event) = events.next().await {
                client.handle_peer_event(event).await;
            }
        });
    }
}

/// A robot connected to a local runtime, which started the session.
async fn robot(runtime: &Arc<Runtime>) -> (Arc<Robot>, Host) {
    let mut host = Host::new();
    let robot = Arc::new(Robot::new(
        host.deps(runtime, None),
        RobotConfig::new(API_URL, MODEL).with_local(true),
    ));
    host.wire(robot.reactor());
    tokio::time::timeout(Duration::from_secs(5), robot.connect())
        .await
        .expect("connect() must not hang")
        .unwrap();
    (robot, host)
}

fn operator(
    runtime: &Arc<Runtime>,
    config: OperatorConfig,
    token: Option<&str>,
) -> (Operator, Host) {
    let mut host = Host::new();
    let operator = Operator::new(host.deps(runtime, token), config);
    host.wire(operator.reactor());
    (operator, host)
}

async fn connect(operator: &Operator) -> Result<(), OperatorError> {
    tokio::time::timeout(Duration::from_secs(5), operator.connect())
        .await
        .expect("connect() must not hang")
}

/// Long enough for anything the runtime sends to reach the client.
async fn settle() {
    tokio::time::sleep(Duration::from_millis(100)).await;
}

#[tokio::test]
async fn an_operator_joins_a_running_session_and_resumes_only_the_views_it_asked_for() {
    let runtime = Arc::new(Runtime::default());
    let (robot, robot_host) = robot(&runtime).await;
    let (operator, host) = operator(
        &runtime,
        OperatorConfig::new(API_URL, SESSION).with_local(true),
        None,
    );

    connect(&operator).await.unwrap();
    settle().await;

    // Joined the robot's session, without starting one.
    assert_eq!(operator.reactor().status(), ReactorStatus::Ready);
    assert_eq!(operator.session_id().as_deref(), Some(SESSION));
    assert!(runtime.saw(Method::Get, "/session"));
    let starts = runtime
        .requests
        .lock()
        .unwrap()
        .iter()
        .filter(|(m, u, _)| *m == Method::Post && u.ends_with("/start_session"))
        .count();
    assert_eq!(starts, 1, "only the robot starts a session");

    // Joined with every output paused.
    let offered = host.connection.offered.lock().unwrap().clone().unwrap();
    assert_eq!(offered.len(), 6);
    assert!(host.connection.sending().is_empty());
    assert!(operator.watched().await.is_empty());

    // The camera by its name: its view, and nothing else.
    let watched = operator.watch(["scene"]).await.unwrap();
    settle().await;
    assert_eq!(watched, ["scene_view"]);
    assert_eq!(host.connection.sending(), ["scene_view"]);
    assert_eq!(*host.connection.active.lock().unwrap(), ["scene_view"]);
    assert_eq!(operator.watched().await, ["scene_view"]);
    for output in ["main_video", "wrist_view", "main_audio"] {
        assert!(!host.connection.sending().contains(&output.to_string()));
    }

    // The robot still receives nothing.
    assert!(robot_host.connection.sending().is_empty());

    // Leaving does not end the robot's session.
    operator.disconnect().await;
    assert_eq!(operator.reactor().status(), ReactorStatus::Disconnected);
    assert!(!runtime.saw(Method::Post, "/stop_session"));
    assert_eq!(robot.reactor().status(), ReactorStatus::Ready);
    robot.disconnect().await;
}

#[tokio::test]
async fn watch_replaces_what_was_watched_and_pauses_the_rest() {
    let runtime = Arc::new(Runtime::default());
    let (robot, _robot_host) = robot(&runtime).await;
    let (operator, host) = operator(
        &runtime,
        OperatorConfig::new(API_URL, SESSION).with_local(true),
        None,
    );
    connect(&operator).await.unwrap();

    // A camera and an output by its own name, in the model's order.
    let watched = operator.watch(["main_video", "wrist"]).await.unwrap();
    assert_eq!(watched, ["main_video", "wrist_view"]);
    assert_eq!(host.connection.sending(), ["main_video", "wrist_view"]);

    // The next watch keeps what it shares, pauses the rest and resumes the new.
    let watched = operator.watch(["wrist", "scene"]).await.unwrap();
    assert_eq!(watched, ["scene_view", "wrist_view"]);
    assert_eq!(host.connection.sending(), ["wrist_view", "scene_view"]);
    assert_eq!(*host.connection.paused.lock().unwrap(), ["main_video"]);
    assert_eq!(operator.watched().await, ["scene_view", "wrist_view"]);

    // Nothing watched pauses everything.
    assert!(operator.watch::<_, &str>([]).await.unwrap().is_empty());
    assert!(host.connection.sending().is_empty());
    assert!(host.connection.active.lock().unwrap().is_empty());
    assert!(operator.watched().await.is_empty());

    operator.disconnect().await;
    robot.disconnect().await;
}

#[tokio::test]
async fn a_name_that_is_neither_a_camera_nor_an_output_changes_nothing() {
    let runtime = Arc::new(Runtime::default());
    let (robot, _robot_host) = robot(&runtime).await;
    let (operator, host) = operator(
        &runtime,
        OperatorConfig::new(API_URL, SESSION).with_local(true),
        None,
    );
    connect(&operator).await.unwrap();
    operator.watch(["scene"]).await.unwrap();

    match operator.watch(["wrist", "elbow"]).await {
        Err(OperatorError::UnknownTrack {
            name,
            cameras,
            outputs,
        }) => {
            assert_eq!(name, "elbow");
            assert_eq!(cameras, ["scene", "wrist"]);
            assert_eq!(
                outputs,
                ["main_video", "scene_view", "wrist_view", "main_audio"]
            );
        }
        other => panic!("expected UnknownTrack, got {other:?}"),
    }
    assert_eq!(host.connection.sending(), ["scene_view"]);
    assert_eq!(operator.watched().await, ["scene_view"]);

    operator.disconnect().await;
    robot.disconnect().await;
}

#[tokio::test]
async fn watch_before_connect_is_refused() {
    let runtime = Arc::new(Runtime::default());
    let (operator, host) = operator(
        &runtime,
        OperatorConfig::new(API_URL, SESSION).with_local(true),
        None,
    );

    assert!(matches!(
        operator.watch(["scene"]).await,
        Err(OperatorError::NotConnected)
    ));
    assert!(host.connection.sending().is_empty());
}

#[tokio::test]
async fn an_operator_joins_through_the_coordinator_with_its_token() {
    let runtime = Arc::new(Runtime::default());
    let (operator, host) = operator(&runtime, OperatorConfig::new(API_URL, SESSION), Some("tok"));

    connect(&operator).await.unwrap();
    operator.watch(["scene"]).await.unwrap();

    let session = format!("/sessions/{SESSION}");
    assert_eq!(
        runtime.authorization(Method::Get, &session).as_deref(),
        Some("Bearer tok")
    );
    assert!(!runtime.saw(Method::Post, "/sessions"));
    assert_eq!(host.connection.sending(), ["scene_view"]);

    // A session this operator joined is left, never terminated.
    operator.disconnect().await;
    assert!(!runtime.saw(Method::Delete, &session));
}

#[tokio::test]
async fn joining_a_session_the_runtime_does_not_serve_fails() {
    let runtime = Arc::new(Runtime::default());
    let (operator, host) = operator(
        &runtime,
        OperatorConfig::new(API_URL, "sess_other").with_local(true),
        None,
    );

    match connect(&operator).await {
        Err(OperatorError::Core(CoreError::InvalidState(message))) => {
            assert!(message.contains("sess_other"), "{message}");
        }
        other => panic!("expected InvalidState, got {other:?}"),
    }
    assert_eq!(operator.reactor().status(), ReactorStatus::Disconnected);
    assert!(host.connection.offered.lock().unwrap().is_none());
}

#[tokio::test]
async fn a_pause_that_fails_leaves_watched_what_the_runtime_still_sends() {
    let runtime = Arc::new(Runtime::default());
    let (robot, _robot_host) = robot(&runtime).await;
    let (operator, host) = operator(
        &runtime,
        OperatorConfig::new(API_URL, SESSION).with_local(true),
        None,
    );
    connect(&operator).await.unwrap();
    operator.watch(["main_video"]).await.unwrap();
    host.connection
        .fail_pause
        .lock()
        .unwrap()
        .push("main_video".into());

    assert!(operator.watch(["scene"]).await.is_err());

    assert_eq!(operator.watched().await, ["main_video"]);
    assert_eq!(host.connection.sending(), ["main_video"]);
    operator.disconnect().await;
    robot.disconnect().await;
}

#[tokio::test]
async fn a_resume_that_fails_keeps_the_resumes_before_it() {
    let runtime = Arc::new(Runtime::default());
    let (robot, _robot_host) = robot(&runtime).await;
    let (operator, host) = operator(
        &runtime,
        OperatorConfig::new(API_URL, SESSION).with_local(true),
        None,
    );
    connect(&operator).await.unwrap();
    host.connection
        .fail_resume
        .lock()
        .unwrap()
        .push("wrist_view".into());

    assert!(operator.watch(["scene", "wrist"]).await.is_err());

    assert_eq!(operator.watched().await, ["scene_view"]);
    assert_eq!(host.connection.sending(), ["scene_view"]);
    operator.disconnect().await;
    robot.disconnect().await;
}
