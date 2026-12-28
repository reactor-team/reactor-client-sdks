//! A [`Robot`] measuring its clock offset to the runtime as it connects and
//! reporting it, and a [`Robot`] and an [`Operator`] handed the model's
//! `robot_status`, typed.
//!
//! The runtime is played in-process: [`LocalRuntime`] answers the HTTP API
//! and the WebRTC signaling, and [`PolicyTransport`] answers the data channel
//! as a robot policy does. Its clock runs [`OFFSET_US`] ahead of the robot's,
//! and each `get_robot_status` crosses a network whose delay each way changes
//! from one round trip to the next, so the round trips are lopsided.

// Only its `reply` is used: this model's `joined` lists `clock_offset` for a robot.
#[allow(dead_code)]
mod support;

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, ThreadId};
use std::time::{Duration, Instant};

use futures::channel::mpsc;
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
use reactor_core::reactor::{Reactor, ReactorDeps};
use reactor_core::runtime::Platform;
use reactor_core::{BoxFut, SharedAuth, SharedHttp, SharedPeer, SharedPlatform};
use reactor_robot::{
    Clock, ClockOffsetError, CommandError, Operator, OperatorConfig, Robot, RobotConfig,
    RobotStatus, OFFSET_ROUNDS,
};
use serde_json::{json, Value};

const API_URL: &str = "http://localhost:8080";
const SESSION: &str = "sess_1";

/// The runtime's clock minus the robot's.
const OFFSET_US: i64 = 3_600_000_000;

/// The delay there and back of each round trip, in milliseconds, in turn.
/// Only one is short; the others are long or lopsided.
const DELAYS_MS: [(u64, u64); 8] = [
    (20, 2),
    (2, 15),
    (25, 0),
    (8, 8),
    (0, 1),
    (0, 25),
    (12, 3),
    (10, 1),
];

/// The commands the model lets each role send.
fn commands_of(role: &str) -> Vec<&'static str> {
    match role {
        "robot" => vec!["join", "observe", "clock_offset", "get_robot_status"],
        _ => vec!["join", "get_robot_status", "set_policy_enabled"],
    }
}

/// A `robot_status` written now on the runtime's clock.
fn status(steps: u64) -> Value {
    json!({
        "runtime_time_us": Clock::new().now_us() + OFFSET_US,
        "steps": steps,
        "connections": {"robot": 1, "operator": 1},
        "refusing": [],
        "sync": {"pushed": 2 * steps, "taken": steps},
        "buffered": {"scene": 1, "state": 1},
        "observe": {"accepted": steps, "evicted": 0, "buffered": 1},
        "unstamped": 0,
        "actions_failed": 0,
        "executed_timeouts": 0,
        "clock_offset_us": null,
        "capture_to_action_p50_ms": null,
        "capture_to_action_p95_ms": null,
        "policy_enabled": true,
    })
}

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
            (Method::Post, "/start_session") | (Method::Get, "/session") => ok(json!({
                "session_id": SESSION,
                "state": "ACTIVE",
                "selected_transport": {"protocol": "webrtc", "version": "1.0"},
                "capabilities": {"protocol_version": "1.0", "tracks": [
                    {"name": "scene", "kind": "video", "direction": "sendonly"},
                ]},
            })),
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

/// The peer connection to the runtime, answering the data channel as a robot
/// policy does.
struct PolicyTransport {
    events: mpsc::UnboundedSender<PeerEvent>,
    runtime: tokio::runtime::Handle,
    /// Whether `get_robot_status` is answered with a status this SDK reads.
    readable: bool,
    /// Each command that reached the model, by name, in order.
    commands: Mutex<Vec<String>>,
    /// Each `offset_us` a `clock_offset` reported. The data channel carries
    /// every number as a float.
    offsets: Mutex<Vec<f64>>,
    /// How many `get_robot_status` were answered.
    rounds: Mutex<usize>,
    /// Whether a `clock_offset` waits, unanswered, for [`PolicyTransport::answer_report`].
    hold_report: AtomicBool,
    /// The request of the `clock_offset` held.
    held_report: Mutex<Option<String>>,
}

impl PolicyTransport {
    /// The model's answer to the `clock_offset` held, for the test to hand
    /// to the client itself.
    fn report_answer(&self) -> PeerEvent {
        let request_id = self
            .held_report
            .lock()
            .unwrap()
            .take()
            .expect("a report held");
        PeerEvent::DataChannelMessage(
            DataServerMessage {
                request_id,
                kind: MessageKind::Response as i32,
                payload: None,
            }
            .encode_to_vec(),
        )
    }

    fn commands(&self) -> Vec<String> {
        self.commands.lock().unwrap().clone()
    }

    fn ack(&self, request_id: String) {
        let encoded = DataServerMessage {
            request_id,
            kind: MessageKind::Response as i32,
            payload: None,
        }
        .encode_to_vec();
        let _ = self
            .events
            .unbounded_send(PeerEvent::DataChannelMessage(encoded));
    }

    /// Sends `robot_status` with `data` to the client, unasked.
    fn broadcast(&self, data: Value) {
        let encoded = DataServerMessage {
            request_id: String::new(),
            kind: MessageKind::Notification as i32,
            payload: Some(data_server_message::Payload::Message(ModelMessage {
                r#type: "robot_status".into(),
                data: value_to_struct(data),
            })),
        }
        .encode_to_vec();
        self.events
            .unbounded_send(PeerEvent::DataChannelMessage(encoded))
            .unwrap();
    }
}

#[reactor_core::async_trait]
impl PeerTransport for PolicyTransport {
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
        self.commands.lock().unwrap().push(command.r#type.clone());
        let data = command.data.map(struct_to_value).unwrap_or(Value::Null);
        match command.r#type.as_str() {
            "join" => {
                let role = data["role"].as_str().unwrap_or_default();
                let joined = json!({
                    "role": role,
                    "step": role == "robot",
                    "commands": commands_of(role),
                });
                support::reply(&self.events, &message.request_id, "joined", joined);
            }
            "get_robot_status" => {
                let round = {
                    let mut rounds = self.rounds.lock().unwrap();
                    *rounds += 1;
                    *rounds - 1
                };
                let (there, back) = DELAYS_MS[round % DELAYS_MS.len()];
                let events = self.events.clone();
                let readable = self.readable;
                let request_id = message.request_id;
                self.runtime.spawn(async move {
                    tokio::time::sleep(Duration::from_millis(there)).await;
                    let data = if readable {
                        status(round as u64)
                    } else {
                        json!({"connections": {}})
                    };
                    tokio::time::sleep(Duration::from_millis(back)).await;
                    support::reply(&events, &request_id, "robot_status", data);
                });
            }
            "clock_offset" => {
                self.offsets
                    .lock()
                    .unwrap()
                    .push(data["offset_us"].as_f64().expect("offset_us, a number"));
                if self.hold_report.load(Ordering::SeqCst) {
                    *self.held_report.lock().unwrap() = Some(message.request_id);
                } else {
                    self.ack(message.request_id);
                }
            }
            _ => self.ack(message.request_id),
        }
        Ok(())
    }

    fn send_control(&self, payload: &[u8]) -> Result<(), CoreError> {
        if support::answer_schema(&self.events, payload) {
            return Ok(());
        }
        let message = ControlClientMessage::decode(payload).expect("a control message");
        if let Some(control_client_message::Payload::PublishTrack(publish)) = message.payload {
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

fn host(
    readable: bool,
) -> (
    Arc<PolicyTransport>,
    ReactorDeps,
    mpsc::UnboundedReceiver<PeerEvent>,
) {
    let (tx, rx) = mpsc::unbounded();
    let transport = Arc::new(PolicyTransport {
        events: tx,
        runtime: tokio::runtime::Handle::current(),
        readable,
        commands: Mutex::default(),
        offsets: Mutex::default(),
        rounds: Mutex::default(),
        hold_report: AtomicBool::new(false),
        held_report: Mutex::default(),
    });
    let deps = ReactorDeps {
        http: Arc::new(LocalRuntime) as SharedHttp,
        auth: Arc::new(StaticAuth(None)) as SharedAuth,
        platform: Arc::new(TokioPlatform) as SharedPlatform,
        peer: transport.clone() as SharedPeer,
    };
    (transport, deps, rx)
}

/// Feeds the connection's events to `client`, as a host does.
fn wire(client: &Arc<Reactor>, mut events: mpsc::UnboundedReceiver<PeerEvent>) {
    let client = client.clone();
    tokio::spawn(async move {
        while let Some(event) = events.next().await {
            client.handle_peer_event(event).await;
        }
    });
}

fn robot(readable: bool) -> (Arc<Robot>, Arc<PolicyTransport>) {
    let (transport, deps, events) = host(readable);
    let robot = Arc::new(Robot::new(
        deps,
        RobotConfig::new(API_URL, "robot-echo").with_local(true),
    ));
    wire(robot.reactor(), events);
    (robot, transport)
}

async fn within<T>(future: impl std::future::Future<Output = T>) -> T {
    tokio::time::timeout(Duration::from_secs(5), future)
        .await
        .expect("must not hang")
}

async fn wait_for(what: &str, done: impl Fn() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(5);
    while !done() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        tokio::time::sleep(Duration::from_millis(2)).await;
    }
}

/// What a status callback saw, and on which threads.
#[derive(Default)]
struct Statuses {
    seen: Mutex<Vec<RobotStatus>>,
    threads: Mutex<Vec<ThreadId>>,
}

impl Statuses {
    fn record(&self, status: RobotStatus) {
        self.threads.lock().unwrap().push(thread::current().id());
        self.seen.lock().unwrap().push(status);
    }

    fn steps(&self) -> Vec<u64> {
        self.seen.lock().unwrap().iter().map(|s| s.steps).collect()
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_robot_reports_the_offset_of_its_shortest_round_trip_once_connected() {
    let (robot, transport) = robot(true);
    within(robot.connect()).await.unwrap();
    // Connecting measures nothing: the host runs the measurement after.
    assert_eq!(transport.commands(), ["join"]);
    assert!(robot.clock_offset().is_none());
    within(robot.run_clock_offset()).await;

    let mut expected = vec!["join".to_string()];
    expected.extend(std::iter::repeat_n(
        "get_robot_status".to_string(),
        OFFSET_ROUNDS,
    ));
    expected.push("clock_offset".to_string());
    assert_eq!(transport.commands(), expected);

    let offset = robot.clock_offset().expect("an offset once connected");
    assert_eq!(
        *transport.offsets.lock().unwrap(),
        [offset.offset_us as f64]
    );
    assert_eq!(offset.samples, OFFSET_ROUNDS);
    // Never further from the truth than half the round trip it came from...
    assert!(
        (offset.offset_us - OFFSET_US).abs() <= offset.uncertainty_us,
        "{offset:?}"
    );
    // ...and that is the short one: every other takes 15 ms or more.
    assert!(offset.rtt_us < 15_000, "{offset:?}");

    // Measured again, it lands in the same place, within both bounds.
    let again = within(robot.measure_clock_offset()).await.unwrap();
    assert!(
        (again.offset_us - offset.offset_us).abs() <= again.uncertainty_us + offset.uncertainty_us,
        "{offset:?} then {again:?}"
    );
    assert_eq!(transport.offsets.lock().unwrap().len(), 2);
    assert_eq!(robot.clock_offset(), Some(again));

    robot.disconnect().await;
    assert!(robot.clock_offset().is_none());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_status_the_robot_cannot_read_leaves_it_connected_without_an_offset() {
    let (robot, transport) = robot(false);
    within(robot.connect()).await.unwrap();
    within(robot.run_clock_offset()).await;
    assert!(robot.clock_offset().is_none());
    assert_eq!(transport.commands(), ["join", "get_robot_status"]);
    assert!(transport.offsets.lock().unwrap().is_empty());
    assert!(within(robot.measure_clock_offset()).await.is_err());
    robot.disconnect().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn every_status_reaches_the_robot_typed_in_order_on_one_sdk_thread() {
    let (robot, transport) = robot(true);
    let statuses = Arc::new(Statuses::default());
    let sink = Arc::clone(&statuses);
    robot.on_status(move |s| sink.record(s));
    within(robot.connect()).await.unwrap();
    within(robot.run_clock_offset()).await;

    // The replies to the measure's get_robot_status arrive as statuses too.
    wait_for("the measure's statuses", || {
        statuses.steps().len() == OFFSET_ROUNDS
    })
    .await;
    for steps in [100, 101, 102] {
        transport.broadcast(status(steps));
    }
    // A malformed one is dropped.
    transport.broadcast(json!({"steps": 103}));
    wait_for("the broadcasts", || {
        statuses.steps().len() == OFFSET_ROUNDS + 3
    })
    .await;
    tokio::time::sleep(Duration::from_millis(50)).await;

    let steps = statuses.steps();
    assert_eq!(
        steps[..OFFSET_ROUNDS],
        (0..OFFSET_ROUNDS as u64).collect::<Vec<_>>()
    );
    assert_eq!(steps[OFFSET_ROUNDS..], [100, 101, 102]);
    let threads = statuses.threads.lock().unwrap().clone();
    assert!(threads.iter().all(|t| *t == threads[0]), "{threads:?}");
    assert_ne!(threads[0], thread::current().id());

    let last = statuses.seen.lock().unwrap().last().unwrap().clone();
    assert_eq!(last.connections["operator"], 1);
    assert_eq!(last.sync["taken"], 102);
    assert!(last.policy_enabled);
    robot.disconnect().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn an_operator_gets_every_status_and_measures_no_offset() {
    let (transport, deps, events) = host(true);
    let operator = Operator::new(deps, OperatorConfig::new(API_URL, SESSION).with_local(true));
    wire(operator.reactor(), events);
    let statuses = Arc::new(Statuses::default());
    let sink = Arc::clone(&statuses);
    operator.on_status(move |s| sink.record(s));
    within(operator.connect()).await.unwrap();
    assert_eq!(transport.commands(), ["join"]);

    transport.broadcast(status(7));
    wait_for("the status", || statuses.steps() == [7]).await;
    assert_ne!(statuses.threads.lock().unwrap()[0], thread::current().id());
    operator.disconnect().await;
}

// On one thread, so the measurement resumes only when this test yields: after
// the model answered its report, and after the robot began to disconnect.
#[tokio::test(flavor = "current_thread")]
async fn an_offset_whose_report_is_answered_as_the_robot_disconnects_is_not_kept() {
    let (robot, transport) = robot(true);
    let robot = Arc::new(robot);
    within(robot.connect()).await.unwrap();
    transport.hold_report.store(true, Ordering::SeqCst);
    let measuring = tokio::spawn({
        let robot = Arc::clone(&robot);
        async move { robot.measure_clock_offset().await }
    });
    wait_for("the report", || {
        transport.held_report.lock().unwrap().is_some()
    })
    .await;

    // The model answers the report; before the measurement takes the answer,
    // the robot disconnects.
    robot
        .reactor()
        .handle_peer_event(transport.report_answer())
        .await;
    within(robot.disconnect()).await;

    let measured = within(measuring).await.unwrap();
    assert!(
        matches!(
            measured,
            Err(ClockOffsetError::Command(CommandError::NotConnected))
        ),
        "{measured:?}"
    );
    assert!(robot.clock_offset().is_none());
}
