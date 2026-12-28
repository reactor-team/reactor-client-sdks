//! Holding: each reason starts a hold once, and the next chunk ends it.
//!
//! [`Holds`] is driven directly, on a time the test sets. A connected
//! [`Robot`] runs against an in-process runtime: [`LocalRuntime`] answers
//! the local HTTP API and the signaling, and [`PolicyTransport`] stands in
//! for the peer connection, answering `join` and sending what the model
//! sends.

#[allow(dead_code)]
mod support;

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use futures::channel::mpsc;
use futures::StreamExt;
use prost::Message as _;
use reactor_core::error::CoreError;
use reactor_core::http::{HttpClient, HttpRequest, HttpResponse, Method, StaticAuth};
use reactor_core::peer::{PeerConnectionState, PeerEvent, PeerTransport, PreparedOffer};
use reactor_core::protocol::session::TrackCapability;
use reactor_core::protocol::webrtc::IceServer;
use reactor_core::protocol::wire::struct_convert::value_to_struct;
use reactor_core::protocol::wire::v1::common::MessageKind;
use reactor_core::protocol::wire::v1::control::{
    control_client_message, control_server_message, ControlClientMessage, ControlServerMessage,
};
use reactor_core::protocol::wire::v1::data::{data_server_message, DataServerMessage};
use reactor_core::protocol::wire::v1::model::ModelMessage;
use reactor_core::protocol::wire::v1::track::PublishTrackResponse;
use reactor_core::runtime::Platform;
use reactor_core::{BoxFut, SharedAuth, SharedHttp, SharedPeer, SharedPlatform};
use reactor_robot::{
    Actions, Clock, Hold, HoldMonitor, HoldReason, Holds, Image, Robot, RobotConfig,
    DEFAULT_ACTION_TIMEOUT_MS,
};
use serde_json::{json, Value};

const API_URL: &str = "http://localhost:8080";

/// A chunk of `step` with `rows` rows 10 ms apart from `capture_time_us`.
fn chunk(step: u64, capture_time_us: i64, rows: usize) -> Actions {
    let chunk: Vec<Vec<f64>> = (0..rows).map(|r| vec![r as f64]).collect();
    Actions::parse(&json!({
        "step": step,
        "capture_time_us": capture_time_us,
        "chunk": chunk,
        "dt_ms": 10.0,
        "generate_ms": 1.0,
        "observation_age_ms": 1.0,
    }))
    .unwrap()
}

#[test]
fn each_reason_starts_one_hold_that_the_next_chunk_ends() {
    let reasons = [
        HoldReason::ActionsFailed,
        HoldReason::Disconnected,
        HoldReason::EpisodeEnded,
        HoldReason::PolicyDisabled,
    ];
    let mut holds = Holds::new(None);
    let mut now_us = 0;
    for (step, reason) in reasons.into_iter().enumerate() {
        // Each round's two chunks are newer than the round before's.
        let step = 20 * step as u64;
        assert_eq!(holds.chunk(&chunk(step, now_us, 2), now_us), None);
        now_us += 5_000;
        let hold = holds.hold(reason, Some("why".into()), now_us).unwrap();
        assert_eq!(
            hold,
            Hold {
                reason,
                since_us: now_us,
                last_step: Some(step),
                detail: Some("why".into()),
            }
        );
        // The same reason, or any other, while the robot holds starts none.
        for again in reasons {
            assert_eq!(holds.hold(again, None, now_us + 1), None, "{again}");
        }
        assert_eq!(holds.held(), Some(&hold));
        now_us += 5_000;
        assert_eq!(
            holds.chunk(&chunk(step + 10, now_us, 2), now_us),
            Some(hold)
        );
        assert_eq!(holds.held(), None);
    }
    assert_eq!(holds.started(), 4);
    assert_eq!(HoldReason::NoActions.to_string(), "no_actions");
    assert_eq!(HoldReason::ActionsFailed.as_str(), "actions_failed");
    assert_eq!(HoldReason::Disconnected.as_str(), "disconnected");
    assert_eq!(HoldReason::EpisodeEnded.as_str(), "episode_ended");
    assert_eq!(HoldReason::PolicyDisabled.as_str(), "policy_disabled");
}

#[test]
fn a_halt_takes_the_place_of_a_hold_and_only_a_chunk_after_the_resume_ends_it() {
    let mut holds = Holds::new(Some(100));
    holds.chunk(&chunk(3, 0, 2), 0);
    let failed = holds.hold(HoldReason::ActionsFailed, None, 1_000).unwrap();
    let halted = holds.halt(Some("operator".into()), 2_000).unwrap();
    assert_eq!(
        halted,
        Hold {
            reason: HoldReason::Halted,
            since_us: 2_000,
            last_step: Some(3),
            detail: Some("operator".into()),
        }
    );
    assert_ne!(holds.held(), Some(&failed));
    assert_eq!(holds.started(), 2);
    assert_eq!(holds.halt(None, 3_000), None, "it is halted already");
    assert_eq!(holds.hold(HoldReason::Disconnected, None, 3_000), None);

    // Neither a chunk nor a new connection ends it, nor does time.
    assert_eq!(holds.chunk(&chunk(4, 4_000, 2), 4_000), None);
    holds.connected();
    holds.sent(4_000);
    assert_eq!(holds.chunk(&chunk(0, 5_000, 2), 5_000), None);
    assert_eq!(holds.poll(10_000_000), None);
    assert!(holds.is_halted());
    assert_eq!(holds.held(), Some(&halted));

    // The robot holds on until a chunk that plays.
    holds.resume(6_000);
    assert!(!holds.is_halted());
    assert_eq!(holds.held(), Some(&halted));
    assert_eq!(holds.chunk(&chunk(1, 5_999, 2), 7_000), None);
    assert_eq!(holds.chunk(&chunk(2, 6_000, 2), 7_000), Some(halted));
    assert_eq!(holds.held(), None);
    // The wait for the next chunk goes on from there, as ever.
    assert_eq!(holds.deadline_us(), Some(26_000 + 100_000));
    assert!(holds.halt(None, 8_000).is_some(), "a halt again");
}

#[test]
fn no_actions_holds_once_action_timeout_ms_passed_after_the_chunk_ran_out() {
    let mut holds = Holds::new(Some(100));
    // Nothing sent yet: no chunk is due.
    assert_eq!(holds.deadline_us(), None);
    assert_eq!(holds.poll(1_000_000), None);

    // The first capture starts the wait; later ones do not move it.
    holds.sent(0);
    holds.sent(50_000);
    assert_eq!(holds.deadline_us(), Some(100_000));
    assert_eq!(holds.poll(99_999), None);
    let hold = holds.poll(100_000).unwrap();
    assert_eq!((hold.reason, hold.last_step), (HoldReason::NoActions, None));
    assert_eq!(holds.poll(500_000), None, "once per hold");
    holds.sent(500_000);
    assert_eq!(holds.deadline_us(), None, "no wait while the robot holds");

    // A chunk ends the hold. Its five rows from 450 ms run out at 500 ms,
    // after it arrived: the next wait starts there.
    assert_eq!(holds.chunk(&chunk(3, 450_000, 5), 480_000), Some(hold));
    assert_eq!(holds.deadline_us(), Some(600_000));
    assert_eq!(holds.poll(599_999), None);
    let again = holds.poll(600_000).unwrap();
    assert_eq!(
        (again.reason, again.last_step),
        (HoldReason::NoActions, Some(3))
    );

    // A chunk whose rows ran out before it arrived waits from its arrival.
    holds.chunk(&chunk(4, 0, 2), 700_000);
    assert_eq!(holds.deadline_us(), Some(800_000));

    // A new connection waits for its first capture, and its steps start over.
    holds.connected();
    assert_eq!(holds.deadline_us(), None);
    holds.sent(900_000);
    let hold = holds.poll(1_000_000).unwrap();
    assert_eq!(hold.last_step, None);
}

#[test]
fn a_repeated_or_older_step_keeps_the_hold_and_the_wait_as_they_were() {
    let mut holds = Holds::new(Some(100));
    assert_eq!(holds.chunk(&chunk(5, 0, 1), 0), None);
    let hold = holds.hold(HoldReason::ActionsFailed, None, 10_000).unwrap();
    // The same step again, or an older one, brings no fresh rows.
    for step in [5, 4] {
        assert_eq!(holds.chunk(&chunk(step, 20_000, 1), 20_000), None);
        assert_eq!(holds.held(), Some(&hold), "step {step}");
        assert_eq!(holds.deadline_us(), None, "step {step}");
    }
    assert_eq!(holds.chunk(&chunk(6, 30_000, 1), 30_000), Some(hold));
    assert_eq!(holds.deadline_us(), Some(140_000));

    // Nor does a repeat move the wait for the next chunk.
    assert_eq!(holds.chunk(&chunk(6, 30_000, 1), 90_000), None);
    assert_eq!(holds.deadline_us(), Some(140_000));
    assert_eq!(holds.poll(140_000).unwrap().last_step, Some(6));
}

#[test]
fn a_hold_started_before_a_callback_is_set_never_reaches_it() {
    let heard = Arc::new(Mutex::new(Vec::new()));
    // Set right after the hold starts, the callback often wins the race with
    // the hold thread; twenty monitors make sure one of them does.
    let monitors: Vec<_> = (0..20)
        .map(|_| {
            let monitor = HoldMonitor::start(Clock::new(), None);
            monitor.hold(HoldReason::ActionsFailed, None);
            let hear = Arc::clone(&heard);
            monitor.set(Arc::new(move |hold: Hold| {
                hear.lock().unwrap().push(hold.reason)
            }));
            monitor
        })
        .collect();
    std::thread::sleep(Duration::from_millis(50));
    assert!(heard.lock().unwrap().is_empty());
    let monitor = &monitors[0];
    assert_eq!(monitor.held().unwrap().reason, HoldReason::ActionsFailed);

    // It still lasts until a chunk; the next hold reaches the callback.
    monitor.chunk(&chunk(1, 0, 1));
    monitor.hold(HoldReason::PolicyDisabled, None);
    let deadline = Instant::now() + Duration::from_secs(5);
    while heard.lock().unwrap().is_empty() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(2));
    }
    assert_eq!(*heard.lock().unwrap(), [HoldReason::PolicyDisabled]);
}

#[test]
fn without_an_action_timeout_the_robot_never_holds_for_no_actions() {
    let mut holds = Holds::new(None);
    holds.sent(0);
    holds.chunk(&chunk(0, 0, 1), 0);
    assert_eq!(holds.deadline_us(), None);
    assert_eq!(holds.poll(i64::MAX), None);
    assert_eq!(
        RobotConfig::new(API_URL, "m").action_timeout_ms,
        Some(DEFAULT_ACTION_TIMEOUT_MS)
    );
}

/// A local runtime's HTTP API and signaling, serving one session of a model
/// with one camera.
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
        let transport = "/sessions/sess_1/transport/webrtc";
        match (req.method, path) {
            (Method::Post, "/start_session") => ok(json!({
                "session_id": "sess_1",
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

/// The peer connection to the runtime: answers `join` as a robot policy
/// does, and sends what the model sends.
struct PolicyTransport {
    events: mpsc::UnboundedSender<PeerEvent>,
}

impl PolicyTransport {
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
        support::answer_join(&self.events, payload);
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

/// A robot on a fresh transport, with the transport's events fed to it in
/// order, and every hold it hears of; not connected yet.
fn robot(config: RobotConfig) -> (Arc<Robot>, Arc<PolicyTransport>, Arc<Mutex<Vec<Hold>>>) {
    let (tx, mut rx) = mpsc::unbounded();
    let transport = Arc::new(PolicyTransport { events: tx });
    let deps = reactor_core::reactor::ReactorDeps {
        http: Arc::new(LocalRuntime) as SharedHttp,
        auth: Arc::new(StaticAuth(None)) as SharedAuth,
        platform: Arc::new(TokioPlatform) as SharedPlatform,
        peer: transport.clone() as SharedPeer,
    };
    let robot = Arc::new(Robot::new(deps, config));
    let client = robot.reactor().clone();
    tokio::spawn(async move {
        while let Some(event) = rx.next().await {
            client.handle_peer_event(event).await;
        }
    });
    let holds = Arc::new(Mutex::new(Vec::new()));
    let heard = Arc::clone(&holds);
    robot.on_hold(move |hold| heard.lock().unwrap().push(hold));
    (robot, transport, holds)
}

async fn connect(robot: &Arc<Robot>) {
    tokio::time::timeout(Duration::from_secs(5), robot.connect())
        .await
        .expect("connect() must not hang")
        .unwrap();
}

/// A robot that waits long enough for its chunks never to hold for
/// `no_actions` here.
fn config() -> RobotConfig {
    RobotConfig::new(API_URL, "robot-echo")
        .with_local(true)
        .with_action_timeout_ms(Some(60_000))
}

/// An `actions` message of `step`, in `episode_id` when given, with one row
/// captured now.
fn actions(robot: &Robot, step: u64, episode_id: Option<u64>) -> Value {
    json!({"type": "actions", "data": {
        "step": step,
        "capture_time_us": robot.clock().now_us(),
        "episode_id": episode_id,
        "chunk": [[0.0]],
        "dt_ms": 20.0,
        "generate_ms": 4.0,
        "observation_age_ms": 6.0,
    }})
}

fn status(policy_enabled: bool) -> Value {
    json!({"type": "robot_status", "data": {
        "runtime_time_us": 1, "steps": 0, "connections": {"robot": 1},
        "policy_enabled": policy_enabled,
    }})
}

async fn wait_for(what: &str, done: impl Fn() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(5);
    while !done() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        tokio::time::sleep(Duration::from_millis(2)).await;
    }
}

/// Waits for the robot's hold to end, then a little longer, so a call that
/// should not come would have.
async fn settle(robot: &Robot) {
    wait_for("the hold to end", || robot.held().is_none()).await;
    tokio::time::sleep(Duration::from_millis(30)).await;
}

fn reasons(holds: &Mutex<Vec<Hold>>) -> Vec<HoldReason> {
    holds.lock().unwrap().iter().map(|h| h.reason).collect()
}

#[tokio::test(flavor = "multi_thread")]
async fn each_reason_from_the_model_calls_on_hold_once_until_the_next_chunk() {
    let (robot, transport, holds) = robot(config());
    connect(&robot).await;
    let (mut step, mut expected) = (0, Vec::new());

    // actions_failed, twice: one hold, with the step that failed.
    transport.broadcast(actions(&robot, step, None));
    for _ in 0..2 {
        transport.broadcast(json!({"type": "actions_failed", "data": {
            "step": step + 1, "capture_time_us": 5, "reason": "RuntimeError: boom",
        }}));
    }
    expected.push(HoldReason::ActionsFailed);
    wait_for("actions_failed", || reasons(&holds) == expected).await;
    let hold = robot.held().unwrap();
    assert_eq!(hold.last_step, Some(0));
    assert_eq!(hold.detail.as_deref(), Some("step 1: RuntimeError: boom"));
    step += 2;
    transport.broadcast(actions(&robot, step, None));
    settle(&robot).await;

    // policy_disabled, with statuses repeating it: one hold. A status with
    // the policy on starts none.
    transport.broadcast(status(true));
    for _ in 0..3 {
        transport.broadcast(status(false));
    }
    expected.push(HoldReason::PolicyDisabled);
    wait_for("policy_disabled", || reasons(&holds) == expected).await;
    transport.broadcast(status(true));
    step += 1;
    transport.broadcast(actions(&robot, step, None));
    settle(&robot).await;

    // episode_ended: chunks of the episode that ended are dropped and end
    // nothing; the first of the next episode ends the hold.
    transport.broadcast(json!({"type": "episode_started", "data": {"episode_id": 1}}));
    step += 1;
    transport.broadcast(actions(&robot, step, Some(1)));
    transport.broadcast(json!({"type": "episode_ended", "data": {
        "episode_id": 1, "result": "success", "steps": 1, "duration_ms": 30.0,
    }}));
    step += 1;
    transport.broadcast(actions(&robot, step, Some(1)));
    expected.push(HoldReason::EpisodeEnded);
    wait_for("episode_ended", || reasons(&holds) == expected).await;
    tokio::time::sleep(Duration::from_millis(30)).await;
    let hold = robot.held().expect("a dropped chunk ends no hold");
    assert_eq!(hold.detail.as_deref(), Some("episode 1 ended as success"));
    transport.broadcast(json!({"type": "episode_started", "data": {"episode_id": 2}}));
    step += 1;
    transport.broadcast(actions(&robot, step, Some(2)));
    settle(&robot).await;

    // disconnected: one hold as the session goes, ended by the first chunk
    // of the next connection.
    robot.disconnect().await;
    expected.push(HoldReason::Disconnected);
    wait_for("disconnected", || reasons(&holds) == expected).await;
    connect(&robot).await;
    tokio::time::sleep(Duration::from_millis(30)).await;
    assert_eq!(robot.held().unwrap().reason, HoldReason::Disconnected);
    transport.broadcast(actions(&robot, 0, None));
    settle(&robot).await;

    assert_eq!(reasons(&holds), expected);
    robot.disconnect().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn no_chunk_within_action_timeout_ms_calls_on_hold_once_until_the_next_chunk() {
    let (robot, transport, holds) = robot(config().with_action_timeout_ms(Some(40)));
    connect(&robot).await;
    // Nothing sent: nothing is due, so no hold however long it waits.
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(reasons(&holds).is_empty());

    let frame = vec![0_u8; 2 * 2 * 3];
    let started = robot.clock().now_us();
    robot
        .send_observation([("scene", Image::rgb8(2, 2, &frame))], None)
        .unwrap();
    wait_for("no_actions", || reasons(&holds) == [HoldReason::NoActions]).await;
    let hold = robot.held().unwrap();
    assert!(hold.since_us - started >= 40_000, "{hold:?}");
    // Captures sent while the robot holds start no other hold.
    for _ in 0..3 {
        robot
            .send_observation([("scene", Image::rgb8(2, 2, &frame))], None)
            .unwrap();
    }
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(reasons(&holds), [HoldReason::NoActions]);

    // A chunk ends it; once it ran out, the robot holds again.
    transport.broadcast(actions(&robot, 0, None));
    wait_for("the second hold", || reasons(&holds).len() == 2).await;
    assert_eq!(reasons(&holds), [HoldReason::NoActions; 2]);
    assert_eq!(holds.lock().unwrap()[1].last_step, Some(0));
    robot.disconnect().await;
}
