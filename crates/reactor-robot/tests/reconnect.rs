//! Reconnecting: a robot that loses its connection holds, reconnects with a
//! backoff, joins, sets its fields and publishes its cameras again, while
//! its run and its playback go on.
//!
//! The runtime is played in-process: [`Runtime`] answers the local HTTP API
//! and the signaling, and can refuse new connections for a while, or forget
//! a session; [`Connection`] answers the channels as a robot policy does,
//! logs what reaches the model, and can drop the link as a network does.

#[allow(dead_code)]
mod support;

use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use futures::channel::{mpsc, oneshot};
use futures::StreamExt;
use prost::Message as _;
use reactor_core::error::CoreError;
use reactor_core::http::{HttpClient, HttpRequest, HttpResponse, Method, StaticAuth};
use reactor_core::peer::{PeerConnectionState, PeerEvent, PeerTransport, PreparedOffer};
use reactor_core::protocol::session::TrackCapability;
use reactor_core::protocol::webrtc::IceServer;
use reactor_core::protocol::wire::struct_convert::{struct_to_value, value_to_struct};
use reactor_core::protocol::wire::v1::common::MessageKind;
use reactor_core::protocol::wire::v1::control::{
    control_client_message, control_server_message, ControlClientMessage, ControlServerMessage,
};
use reactor_core::protocol::wire::v1::data::{
    data_client_message, data_server_message, DataClientMessage, DataServerMessage,
};
use reactor_core::protocol::wire::v1::model::ModelMessage;
use reactor_core::protocol::wire::v1::track::PublishTrackResponse;
use reactor_core::reactor::ReactorDeps;
use reactor_core::runtime::Platform;
use reactor_core::{BoxFut, SharedAuth, SharedHttp, SharedPeer, SharedPlatform};
use reactor_robot::{
    ActionRow, CameraFrame, ConnectionEvent, ConnectionState, Hold, HoldReason, ReconnectConfig,
    Robot, RobotConfig,
};
use serde_json::{json, Value};

const API_URL: &str = "http://localhost:8080";

/// The commands the model lets the robot send.
const ROBOT_COMMANDS: [&str; 4] = ["join", "observe", "set_task", "executed"];

/// The local HTTP API and the signaling of a runtime that starts sessions
/// `sess_1`, `sess_2`, and so on.
#[derive(Default)]
struct Runtime {
    sessions: AtomicU32,
    /// Refuses every request about a session, as a network that is down.
    down: AtomicBool,
    /// Sessions the runtime no longer keeps, below this number.
    forgotten_below: AtomicU32,
    /// Every request, as `METHOD path`.
    requests: Mutex<Vec<String>>,
    /// Holds the next request about a session until this sender's
    /// receiver is dropped: an attempt caught in flight.
    stall_next: Mutex<Option<oneshot::Receiver<()>>>,
    /// A request is stalled, or was.
    stalled: AtomicBool,
    /// The stalled request was dropped before it was answered.
    abandoned: Arc<AtomicBool>,
}

/// Marks a stalled request abandoned when it is dropped unanswered.
struct Abandoned(Arc<AtomicBool>);

impl Drop for Abandoned {
    fn drop(&mut self) {
        self.0.store(true, Ordering::SeqCst);
    }
}

impl Runtime {
    fn starts(&self) -> usize {
        let requests = self.requests.lock().unwrap();
        requests
            .iter()
            .filter(|r| r.ends_with("/start_session"))
            .count()
    }
}

#[reactor_core::async_trait]
impl HttpClient for Runtime {
    async fn request(&self, req: HttpRequest) -> Result<HttpResponse, CoreError> {
        let respond = |status: u16, body: Value| {
            Ok(HttpResponse {
                status,
                headers: vec![],
                body: body.to_string().into_bytes(),
            })
        };
        let path = req
            .url
            .strip_prefix(API_URL)
            .unwrap_or(&req.url)
            .to_string();
        self.requests
            .lock()
            .unwrap()
            .push(format!("{:?} {path}", req.method));
        if (req.method, path.as_str()) == (Method::Post, "/start_session") {
            let n = self.sessions.fetch_add(1, Ordering::SeqCst) + 1;
            return respond(
                200,
                json!({
                    "session_id": format!("sess_{n}"),
                    "state": "ACTIVE",
                    "selected_transport": {"protocol": "webrtc", "version": "1.0"},
                    "capabilities": {"protocol_version": "1.0", "emission_fps": 50.0, "tracks": [
                        {"name": "scene", "kind": "video", "direction": "sendonly"},
                    ]},
                }),
            );
        }
        if (req.method, path.as_str()) == (Method::Post, "/stop_session") {
            return respond(200, json!({}));
        }
        let Some(rest) = path.strip_prefix("/sessions/sess_") else {
            return Err(CoreError::Http(format!("runtime: no route for {path}")));
        };
        let (n, route) = rest.split_once('/').unwrap_or((rest, ""));
        let n: u32 = n.parse().unwrap_or(0);
        if n < self.forgotten_below.load(Ordering::SeqCst) {
            return respond(404, json!({"detail": "no such session"}));
        }
        if self.down.load(Ordering::SeqCst) {
            return Err(CoreError::Http("connection refused".into()));
        }
        let stall = self.stall_next.lock().unwrap().take();
        if let Some(release) = stall {
            let abandoned = Abandoned(Arc::clone(&self.abandoned));
            self.stalled.store(true, Ordering::SeqCst);
            let _ = release.await;
            std::mem::forget(abandoned);
        }
        match (req.method, route) {
            (Method::Get, "transport/webrtc/ice_servers") => {
                respond(200, json!({"ice_servers": []}))
            }
            (Method::Post, "transport/webrtc/connections") => {
                respond(200, json!({"connection_id": 1}))
            }
            // A reconnect puts a new offer on the connection it had.
            (Method::Post | Method::Put, "transport/webrtc/connections/1/sdp_params")
            | (Method::Post, "transport/webrtc/connections/1/ice_candidates") => {
                respond(200, json!({}))
            }
            (Method::Get, "transport/webrtc/connections/1/sdp_params") => {
                respond(200, json!({"sdp_answer": "answer"}))
            }
            _ => Err(CoreError::Http(format!(
                "runtime: no route for {:?} {path}",
                req.method
            ))),
        }
    }
}

/// The robot's peer connection, with the runtime's end of its channels.
struct Connection {
    events: mpsc::UnboundedSender<PeerEvent>,
    /// What reached the model, in order: `join`, `set_<field> <data>`,
    /// `publish <camera>`.
    log: Mutex<Vec<String>>,
    /// The `executed` reports that reached the model, as `<step> <rows>`.
    executed: Mutex<Vec<String>>,
    /// The stamp of each frame the encoder took.
    frames: Mutex<Vec<i64>>,
}

impl Connection {
    fn log(&self) -> Vec<String> {
        self.log.lock().unwrap().clone()
    }

    fn frames(&self) -> Vec<i64> {
        self.frames.lock().unwrap().clone()
    }

    /// Drops the link, as a network does: the peer connection fails.
    fn drop_link(&self) {
        let _ = self
            .events
            .unbounded_send(PeerEvent::ConnectionStateChanged(
                PeerConnectionState::Failed,
            ));
    }

    /// Sends `message` from the model, as the runtime broadcasts it.
    fn broadcast(&self, message: Value) {
        let encoded = DataServerMessage {
            request_id: String::new(),
            kind: MessageKind::Notification as i32,
            payload: Some(data_server_message::Payload::Message(ModelMessage {
                r#type: message["type"].as_str().unwrap().into(),
                data: value_to_struct(message["data"].clone()),
            })),
        }
        .encode_to_vec();
        let _ = self
            .events
            .unbounded_send(PeerEvent::DataChannelMessage(encoded));
    }
}

#[reactor_core::async_trait]
impl PeerTransport for Connection {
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
        let message = DataClientMessage::decode(payload).expect("a data message");
        let Some(data_client_message::Payload::Command(command)) = message.payload else {
            return Ok(());
        };
        let data = command.data.map(struct_to_value).unwrap_or(Value::Null);
        let kind = command.r#type.as_str();
        let entry = match kind {
            "observe" => return Ok(()),
            "executed" => {
                let report = format!("{} {}", data["step"], data["rows"]);
                self.executed.lock().unwrap().push(report);
                return Ok(());
            }
            "join" => kind.to_string(),
            _ => format!("{kind} {data}"),
        };
        self.log.lock().unwrap().push(entry);
        let reply = (kind == "join").then(|| {
            data_server_message::Payload::Message(ModelMessage {
                r#type: "joined".into(),
                data: value_to_struct(json!({
                    "role": data["role"],
                    "step": true,
                    "commands": ROBOT_COMMANDS,
                })),
            })
        });
        let encoded = DataServerMessage {
            request_id: message.request_id,
            kind: MessageKind::Response as i32,
            payload: reply,
        }
        .encode_to_vec();
        let _ = self
            .events
            .unbounded_send(PeerEvent::DataChannelMessage(encoded));
        Ok(())
    }

    fn send_control(&self, payload: &[u8]) -> Result<(), CoreError> {
        if support::answer_schema(&self.events, payload) {
            return Ok(());
        }
        let message = ControlClientMessage::decode(payload).expect("a control message");
        if let Some(control_client_message::Payload::PublishTrack(publish)) = message.payload {
            self.log
                .lock()
                .unwrap()
                .push(format!("publish {}", publish.name));
            let reply = ControlServerMessage {
                request_id: message.request_id,
                kind: MessageKind::Response as i32,
                payload: Some(control_server_message::Payload::PublishTrack(
                    PublishTrackResponse { name: publish.name },
                )),
            };
            let _ = self
                .events
                .unbounded_send(PeerEvent::ControlChannelMessage(reply.encode_to_vec()));
        }
        Ok(())
    }

    async fn set_track_direction(&self, _: &str, _: bool) -> Result<(), CoreError> {
        Ok(())
    }

    async fn close(&self) -> Result<(), CoreError> {
        Ok(())
    }

    fn push_video_frame(&self, _: &str, _: &[u8], _: u32, _: u32) {}

    fn push_video_frame_with_metadata_at(
        &self,
        _: &str,
        _: &[u8],
        _: u32,
        _: u32,
        _: &[u8],
        capture_time_us: i64,
    ) {
        self.frames.lock().unwrap().push(capture_time_us);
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

/// What a robot heard: its holds, the steps of its connection, and the rows
/// it played.
#[derive(Default)]
struct Heard {
    holds: Mutex<Vec<Hold>>,
    connection: Mutex<Vec<ConnectionEvent>>,
    rows: Mutex<Vec<(u64, usize)>>,
}

impl Heard {
    fn states(&self) -> Vec<ConnectionState> {
        let events = self.connection.lock().unwrap();
        events.iter().map(|e| e.state).collect()
    }

    fn last(&self, state: ConnectionState) -> Option<ConnectionEvent> {
        let events = self.connection.lock().unwrap();
        events.iter().rev().find(|e| e.state == state).cloned()
    }

    fn holds(&self) -> Vec<HoldReason> {
        self.holds
            .lock()
            .unwrap()
            .iter()
            .map(|h| h.reason)
            .collect()
    }

    fn rows(&self) -> Vec<(u64, usize)> {
        self.rows.lock().unwrap().clone()
    }
}

/// A robot with `config` on `runtime`, reading `scene`, setting `task`,
/// playing its chunks, and kept connected; not connected yet.
fn kept_robot(
    config: RobotConfig,
    runtime: Arc<Runtime>,
) -> (Arc<Robot>, Arc<Connection>, Arc<Heard>) {
    let (robot, connection, heard, _driver) = driven_robot(config, runtime);
    (robot, connection, heard)
}

/// [`kept_robot`], with the task that keeps it connected.
fn driven_robot(
    config: RobotConfig,
    runtime: Arc<Runtime>,
) -> (
    Arc<Robot>,
    Arc<Connection>,
    Arc<Heard>,
    tokio::task::JoinHandle<()>,
) {
    let (tx, mut rx) = mpsc::unbounded();
    let connection = Arc::new(Connection {
        events: tx,
        log: Mutex::default(),
        executed: Mutex::default(),
        frames: Mutex::default(),
    });
    let deps = ReactorDeps {
        http: runtime as SharedHttp,
        auth: Arc::new(StaticAuth(None)) as SharedAuth,
        platform: Arc::new(TokioPlatform) as SharedPlatform,
        peer: connection.clone() as SharedPeer,
    };
    let robot = Arc::new(Robot::new(deps, config));
    let client = robot.reactor().clone();
    tokio::spawn(async move {
        while let Some(event) = rx.next().await {
            client.handle_peer_event(event).await;
        }
    });
    let driver = tokio::spawn(robot.keep_connected());

    let heard = Arc::new(Heard::default());
    let to = Arc::clone(&heard);
    robot.on_hold(move |hold| to.holds.lock().unwrap().push(hold));
    let to = Arc::clone(&heard);
    robot.on_connection(move |event| to.connection.lock().unwrap().push(event));
    let to = Arc::clone(&heard);
    robot.execute(move |row: ActionRow| to.rows.lock().unwrap().push((row.step(), row.index)));
    robot.camera("scene", || Some(CameraFrame::rgb8(2, 2, vec![7; 12])));
    drop(robot.set([("task", json!("pick"))]));
    (robot, connection, heard, driver)
}

/// Reconnects within a few milliseconds, so the tests run fast.
fn quick() -> ReconnectConfig {
    ReconnectConfig {
        initial_ms: 5,
        max_ms: 20,
        max_attempts: None,
    }
}

fn config(reconnect: Option<ReconnectConfig>) -> RobotConfig {
    RobotConfig::new(API_URL, "robot-echo")
        .with_local(true)
        .with_action_timeout_ms(Some(60_000))
        .with_reconnect(reconnect)
}

/// An `actions` message of `step` with two rows, captured now.
fn actions(robot: &Robot, step: u64) -> Value {
    json!({"type": "actions", "data": {
        "step": step,
        "capture_time_us": robot.clock().now_us(),
        "chunk": [[0.0], [1.0]],
        "dt_ms": 5.0,
        "generate_ms": 1.0,
        "observation_age_ms": 1.0,
    }})
}

async fn wait_for(what: &str, done: impl Fn() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(5);
    while !done() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        tokio::time::sleep(Duration::from_millis(2)).await;
    }
}

async fn connect(robot: &Arc<Robot>) {
    tokio::time::timeout(Duration::from_secs(5), robot.connect())
        .await
        .expect("connect() must not hang")
        .unwrap();
}

/// What a connect sends the model, in order.
const CONNECTS: [&str; 3] = ["join", r#"set_task {"task":"pick"}"#, "publish scene"];

#[tokio::test(flavor = "multi_thread")]
async fn a_lost_connection_holds_then_comes_back_joined_set_and_published_while_run_and_execute_go_on(
) {
    let runtime = Arc::new(Runtime::default());
    let (robot, connection, heard) = kept_robot(config(Some(quick())), Arc::clone(&runtime));
    connect(&robot).await;
    assert_eq!(connection.log(), CONNECTS);
    let run = robot.start(Some(100.0)).unwrap();

    connection.broadcast(actions(&robot, 0));
    wait_for("the first chunk to play", || heard.rows().len() == 2).await;
    wait_for("frames", || connection.frames().len() >= 3).await;

    let lost_us = robot.clock().now_us();
    connection.drop_link();
    wait_for("the robot to reconnect", || {
        heard.states().last() == Some(&ConnectionState::Reconnected)
    })
    .await;
    assert_eq!(heard.holds(), [HoldReason::Disconnected]);
    let states = heard.states();
    assert_eq!(
        &states[..3],
        [
            ConnectionState::Connected,
            ConnectionState::Disconnected,
            ConnectionState::Reconnecting
        ],
        "{states:?}"
    );
    let back = heard.last(ConnectionState::Reconnected).unwrap();
    assert_eq!(
        back.session_id.as_deref(),
        Some("sess_1"),
        "the same session"
    );
    assert!(back.attempt >= 1);
    assert_eq!(runtime.starts(), 1, "no new session");

    // Joined again, its fields set again, its camera published again.
    let log = connection.log();
    assert_eq!(log, [CONNECTS, CONNECTS].concat(), "{log:?}");
    assert!(robot.joined().is_some());

    // The run went on through the loss, and its frames reach the new
    // connection: each a capture taken after the link dropped.
    assert!(!run.stopped());
    let before = connection.frames().len();
    wait_for("frames on the new connection", || {
        connection.frames().len() >= before + 3
    })
    .await;
    assert!(connection.frames()[before..].iter().all(|&s| s > lost_us));

    // The hold lasts until the first chunk of the new connection, which
    // plays.
    assert_eq!(robot.held().unwrap().reason, HoldReason::Disconnected);
    connection.broadcast(actions(&robot, 1));
    wait_for("the chunk after the reconnect to play", || {
        heard.rows().len() == 4
    })
    .await;
    assert_eq!(heard.rows(), [(0, 0), (0, 1), (1, 0), (1, 1)]);
    assert!(robot.held().is_none());
    // Each chunk is reported played, the one before the loss and the one
    // after.
    wait_for("both reports", || {
        connection.executed.lock().unwrap().len() == 2
    })
    .await;
    assert_eq!(*connection.executed.lock().unwrap(), ["0.0 2.0", "1.0 2.0"]);

    robot.disconnect().await;
    assert!(run.stopped());
}

#[tokio::test(flavor = "multi_thread")]
async fn the_attempts_back_off_until_the_network_is_back() {
    let runtime = Arc::new(Runtime::default());
    let (robot, connection, heard) = kept_robot(config(Some(quick())), Arc::clone(&runtime));
    connect(&robot).await;
    runtime.down.store(true, Ordering::SeqCst);
    connection.drop_link();
    wait_for("three attempts", || {
        heard
            .states()
            .iter()
            .filter(|s| **s == ConnectionState::Reconnecting)
            .count()
            >= 3
    })
    .await;
    assert!(robot.joined().is_none());
    let failed = heard.last(ConnectionState::Reconnecting).unwrap();
    assert!(
        failed
            .detail
            .as_deref()
            .unwrap()
            .contains("connection refused"),
        "{failed:?}"
    );

    runtime.down.store(false, Ordering::SeqCst);
    wait_for("the robot to reconnect", || {
        heard.states().last() == Some(&ConnectionState::Reconnected)
    })
    .await;
    let back = heard.last(ConnectionState::Reconnected).unwrap();
    assert!(back.attempt >= 3, "{back:?}");
    assert_eq!(connection.log(), [CONNECTS, CONNECTS].concat());
    robot.disconnect().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_session_the_runtime_no_longer_keeps_is_replaced_by_a_new_one() {
    let runtime = Arc::new(Runtime::default());
    let (robot, connection, heard) = kept_robot(config(Some(quick())), Arc::clone(&runtime));
    connect(&robot).await;
    assert_eq!(robot.session_id().as_deref(), Some("sess_1"));
    runtime.forgotten_below.store(2, Ordering::SeqCst);
    connection.drop_link();
    wait_for("the robot to reconnect", || {
        heard.states().last() == Some(&ConnectionState::Reconnected)
    })
    .await;
    let back = heard.last(ConnectionState::Reconnected).unwrap();
    assert_eq!(back.session_id.as_deref(), Some("sess_2"));
    assert_eq!(robot.session_id().as_deref(), Some("sess_2"));
    assert_eq!(runtime.starts(), 2);
    assert_eq!(connection.log(), [CONNECTS, CONNECTS].concat());
    robot.disconnect().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn it_gives_up_after_max_attempts_and_is_disconnected() {
    let runtime = Arc::new(Runtime::default());
    let two = ReconnectConfig {
        max_attempts: Some(2),
        ..quick()
    };
    let (robot, connection, heard) = kept_robot(config(Some(two)), Arc::clone(&runtime));
    connect(&robot).await;
    let run = robot.start(Some(100.0)).unwrap();
    runtime.down.store(true, Ordering::SeqCst);
    connection.drop_link();
    wait_for("the robot to give up", || {
        heard.states().last() == Some(&ConnectionState::Failed)
    })
    .await;
    assert_eq!(
        heard.states(),
        [
            ConnectionState::Connected,
            ConnectionState::Disconnected,
            ConnectionState::Reconnecting,
            ConnectionState::Reconnecting,
            ConnectionState::Failed,
        ]
    );
    let failed = heard.last(ConnectionState::Failed).unwrap();
    assert_eq!(failed.attempt, 2);
    assert!(failed
        .detail
        .unwrap()
        .starts_with("gave up after 2 attempts"));
    assert!(robot.session_id().is_none(), "disconnected");
    wait_for("the run to stop", || run.stopped()).await;

    // A robot that gave up connects anew.
    runtime.down.store(false, Ordering::SeqCst);
    connect(&robot).await;
    assert!(robot.joined().is_some());
    robot.disconnect().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn disconnect_stops_a_reconnect_and_without_reconnect_the_robot_stays_down() {
    let runtime = Arc::new(Runtime::default());
    let (robot, connection, heard) = kept_robot(config(Some(quick())), Arc::clone(&runtime));
    connect(&robot).await;
    runtime.down.store(true, Ordering::SeqCst);
    connection.drop_link();
    wait_for("an attempt", || {
        heard.states().contains(&ConnectionState::Reconnecting)
    })
    .await;
    robot.disconnect().await;
    let seen = heard.states().len();
    runtime.down.store(false, Ordering::SeqCst);
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(heard.states().len(), seen, "no attempt after disconnect");
    assert!(robot.session_id().is_none());

    let runtime = Arc::new(Runtime::default());
    let (robot, connection, heard) = kept_robot(config(None), Arc::clone(&runtime));
    connect(&robot).await;
    connection.drop_link();
    wait_for("the loss", || heard.states().len() == 2).await;
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(
        heard.states(),
        [ConnectionState::Connected, ConnectionState::Disconnected]
    );
    assert_eq!(heard.holds(), [HoldReason::Disconnected]);
    assert!(robot.session_id().is_none());
    assert_eq!(connection.log(), CONNECTS);

    // A robot disconnected on purpose is not reconnected.
    let runtime = Arc::new(Runtime::default());
    let (robot, _connection, heard) = kept_robot(config(Some(quick())), Arc::clone(&runtime));
    connect(&robot).await;
    robot.disconnect().await;
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(heard.states(), [ConnectionState::Connected]);
}

/// Waits a minute before each attempt: once it said it reconnects, the
/// robot is waiting.
fn slow() -> ReconnectConfig {
    ReconnectConfig {
        initial_ms: 60_000,
        max_ms: 60_000,
        max_attempts: None,
    }
}

/// The robot is connected, joined, and plays a chunk.
async fn assert_usable(robot: &Robot, connection: &Connection, heard: &Heard) {
    // Long enough for a cleanup left from the reconnect stopped to land.
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(robot.joined().is_some(), "joined");
    assert!(robot.session_id().is_some(), "connected");
    let rows = heard.rows().len();
    // Its first row owns a second, so it plays however busy the machine is.
    let mut chunk = actions(robot, 0);
    chunk["data"]["dt_ms"] = json!(1000.0);
    connection.broadcast(chunk);
    wait_for("the chunk to play", || heard.rows().len() > rows).await;
    assert!(robot.joined().is_some());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_connect_right_after_disconnect_stopped_a_waiting_reconnect_stays_joined() {
    let runtime = Arc::new(Runtime::default());
    let (robot, connection, heard) = kept_robot(config(Some(slow())), Arc::clone(&runtime));
    connect(&robot).await;
    runtime.down.store(true, Ordering::SeqCst);
    connection.drop_link();
    wait_for("the wait before the first attempt", || {
        heard.states().contains(&ConnectionState::Reconnecting)
    })
    .await;

    tokio::time::timeout(Duration::from_secs(1), robot.disconnect())
        .await
        .expect("a waiting reconnect stops at once");
    runtime.down.store(false, Ordering::SeqCst);
    connect(&robot).await;
    assert_usable(&robot, &connection, &heard).await;
    robot.disconnect().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_connect_right_after_disconnect_stopped_an_attempt_in_flight_stays_joined() {
    let runtime = Arc::new(Runtime::default());
    let (robot, connection, heard) = kept_robot(config(Some(quick())), Arc::clone(&runtime));
    connect(&robot).await;
    let (_release, stalled) = oneshot::channel();
    *runtime.stall_next.lock().unwrap() = Some(stalled);
    connection.drop_link();
    wait_for("an attempt in flight", || {
        runtime.stalled.load(Ordering::SeqCst)
    })
    .await;

    tokio::time::timeout(Duration::from_secs(5), robot.disconnect())
        .await
        .expect("disconnect must not hang");
    assert!(
        runtime.abandoned.load(Ordering::SeqCst),
        "disconnect returns once the attempt it stopped has ended"
    );
    assert!(robot.session_id().is_none());

    connect(&robot).await;
    assert_usable(&robot, &connection, &heard).await;
    assert!(
        !heard.states().contains(&ConnectionState::Reconnected),
        "the attempt stopped never tells it reconnected"
    );
    robot.disconnect().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_robot_dropped_while_its_reconnect_waits_is_dropped_and_the_driver_ends() {
    let runtime = Arc::new(Runtime::default());
    let (robot, connection, heard, driver) =
        driven_robot(config(Some(slow())), Arc::clone(&runtime));
    connect(&robot).await;
    runtime.down.store(true, Ordering::SeqCst);
    connection.drop_link();
    wait_for("the wait before the first attempt", || {
        heard.states().contains(&ConnectionState::Reconnecting)
    })
    .await;

    let weak = Arc::downgrade(&robot);
    drop(robot);
    assert!(
        weak.upgrade().is_none(),
        "the reconnect keeps no robot alive"
    );
    tokio::time::timeout(Duration::from_secs(5), driver)
        .await
        .expect("the driver ends with the robot")
        .unwrap();
}
