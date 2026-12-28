//! Reporting what the robot played of each chunk: `executed {step, rows}`,
//! where `rows` counts the rows played, not the rows received.
//!
//! [`Playback`] and [`Executor`] are driven directly, on a time the test
//! sets or on the robot's clock. A connected [`Robot`] runs against an
//! in-process runtime: [`LocalRuntime`] answers the local HTTP API and the
//! signaling, and [`PolicyTransport`] stands in for the peer connection,
//! answering `join` and keeping every `executed` the robot sends.

#[allow(dead_code)]
mod support;

use std::sync::{Arc, Mutex};
use std::thread;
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
use reactor_core::runtime::Platform;
use reactor_core::{BoxFut, SharedAuth, SharedHttp, SharedPeer, SharedPlatform};
use reactor_robot::{
    ActionRow, Actions, Clock, ExecutedError, ExecutedReport, Executor, HoldReason, Next, Playback,
    Robot, RobotConfig, RowOutcome,
};
use serde_json::{json, Value};

const API_URL: &str = "http://localhost:8080";

fn chunk(step: u64, capture_time_us: i64, rows: usize, dt_ms: f64) -> Actions {
    let chunk: Vec<Vec<f64>> = (0..rows).map(|r| vec![r as f64, step as f64]).collect();
    Actions::parse(&json!({
        "step": step,
        "capture_time_us": capture_time_us,
        "chunk": chunk,
        "dt_ms": dt_ms,
        "names": ["j0", "j1"],
        "generate_ms": 1.0,
        "observation_age_ms": 1.0,
    }))
    .unwrap()
}

/// Plays every row `playback` hands on at `now_us`, until it waits or idles.
fn play_due(playback: &mut Playback, now_us: i64) -> Vec<usize> {
    let mut played = Vec::new();
    while let Next::Play(row) = playback.next(now_us) {
        played.push(row.index);
    }
    played
}

#[test]
fn a_chunk_done_reports_the_rows_played_not_the_rows_received() {
    let mut playback = Playback::new();
    // Five rows, 10 ms apart from 0; reached at 25 ms, rows 0 and 1 are late.
    playback.offer(chunk(7, 0, 5, 10.0));
    assert_eq!(play_due(&mut playback, 25_000), [2]);
    assert_eq!(playback.take_done(), None, "the chunk is not done yet");
    assert_eq!(play_due(&mut playback, 30_000), [3]);
    assert_eq!(play_due(&mut playback, 40_000), [4]);
    assert_eq!(playback.next(45_000), Next::Idle);

    assert_eq!(
        playback.take_done(),
        Some(ExecutedReport { step: 7, rows: 3 })
    );
    assert_eq!(playback.take_done(), None, "a report is taken once");
    let stats = playback.stats();
    assert_eq!((stats.played, stats.late), (3, 2));
}

#[test]
fn a_chunk_reached_only_late_reports_no_rows() {
    let mut playback = Playback::new();
    playback.offer(chunk(2, 0, 3, 10.0));
    assert_eq!(playback.next(1_000_000), Next::Idle);
    assert_eq!(
        playback.take_done(),
        Some(ExecutedReport { step: 2, rows: 0 })
    );
}

#[test]
fn a_replaced_or_cleared_chunk_makes_no_report() {
    let mut playback = Playback::new();
    playback.offer(chunk(1, 0, 4, 10.0));
    assert_eq!(play_due(&mut playback, 0), [0]);
    // Step 2 replaces step 1 after one row: only step 2 is reported.
    playback.offer(chunk(2, 10_000, 2, 10.0));
    assert_eq!(play_due(&mut playback, 10_000), [0]);
    assert_eq!(play_due(&mut playback, 20_000), [1]);
    assert_eq!(playback.next(30_000), Next::Idle);
    assert_eq!(
        playback.take_done(),
        Some(ExecutedReport { step: 2, rows: 2 })
    );

    playback.offer(chunk(3, 40_000, 2, 10.0));
    assert_eq!(play_due(&mut playback, 40_000), [0]);
    playback.clear();
    assert_eq!(playback.next(60_000), Next::Idle);
    assert_eq!(playback.take_done(), None);
}

#[test]
fn a_row_that_failed_is_not_counted() {
    let mut playback = Playback::new();
    playback.offer(chunk(4, 0, 2, 10.0));
    let Next::Play(first) = playback.next(0) else {
        panic!("row 0 is due");
    };
    playback.fail(&first);
    // Only the row last handed on can fail: failing it again changes nothing.
    playback.fail(&first);
    assert_eq!(play_due(&mut playback, 10_000), [1]);
    assert_eq!(playback.next(20_000), Next::Idle);
    assert_eq!(
        playback.take_done(),
        Some(ExecutedReport { step: 4, rows: 1 })
    );
    let stats = playback.stats();
    assert_eq!((stats.played, stats.failed), (1, 1));
}

#[test]
fn a_chunk_halted_is_reported_at_the_resume_with_the_rows_it_played() {
    let mut playback = Playback::new();
    playback.offer(chunk(4, 0, 5, 10.0));
    assert_eq!(play_due(&mut playback, 0), [0]);
    let Next::Play(row) = playback.next(10_000) else {
        panic!("row 1 is due");
    };
    // Halted while row 1 is being played, which then fails.
    playback.halt();
    playback.fail(&row);
    assert_eq!(playback.next(20_000), Next::Idle);
    assert_eq!(playback.take_done(), None, "a model that waits, waits on");

    playback.resume(20_000);
    assert_eq!(
        playback.take_done(),
        Some(ExecutedReport { step: 4, rows: 1 })
    );
    assert_eq!(playback.take_done(), None);
}

#[test]
fn a_chunk_that_came_during_the_halt_is_the_one_reported_and_one_too_old_after_it_at_once() {
    let mut playback = Playback::new();
    playback.offer(chunk(4, 0, 5, 10.0));
    assert_eq!(play_due(&mut playback, 0), [0]);
    playback.halt();
    playback.offer(chunk(5, 20_000, 5, 10.0));
    assert_eq!(playback.take_done(), None);
    playback.resume(50_000);
    // The model takes a report of the newest step alone.
    assert_eq!(
        playback.take_done(),
        Some(ExecutedReport { step: 5, rows: 0 })
    );
    // Computed before the resume: dropped, and the model told, so one that
    // waits for the robot takes an observation of now.
    playback.offer(chunk(6, 49_999, 5, 10.0));
    assert_eq!(
        playback.take_done(),
        Some(ExecutedReport { step: 6, rows: 0 })
    );
    // A chunk done before the halt was reported then: nothing is left to say.
    playback.offer(chunk(7, 50_000, 1, 10.0));
    assert_eq!(playback.next(60_000), Next::Idle);
    assert!(playback.take_done().is_some());
    playback.halt();
    playback.resume(70_000);
    assert_eq!(playback.take_done(), None);
}

/// Waits up to 5 s for `done`.
fn wait_until(what: &str, done: impl Fn() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(5);
    while !done() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        thread::sleep(Duration::from_millis(1));
    }
}

#[test]
fn the_executor_reports_each_chunk_after_its_last_row_without_the_rows_that_failed() {
    let clock = Clock::new();
    let events = Arc::new(Mutex::new(Vec::new()));
    let rows = Arc::clone(&events);
    let executor = Executor::start(
        clock,
        Arc::new(move |row: ActionRow| {
            rows.lock().unwrap().push(format!("row {}", row.index));
            if row.index == 1 {
                panic!("the robot refused the row");
            }
            RowOutcome::Played
        }),
    );
    let reports = Arc::clone(&events);
    executor.on_done(Arc::new(move |report: ExecutedReport| {
        reports
            .lock()
            .unwrap()
            .push(format!("done {} {}", report.step, report.rows));
    }));

    // Captured 30 ms ahead, so every row is still to come.
    executor.offer(chunk(5, clock.now_us() + 30_000, 3, 15.0));
    wait_until("the report", || {
        events.lock().unwrap().iter().any(|e| e.starts_with("done"))
    });

    let events = events.lock().unwrap().clone();
    let stats = executor.stats();
    let played = 3 - stats.late as usize - stats.failed as usize;
    assert_eq!(events.last().unwrap(), &format!("done 5 {played}"));
    assert_eq!(
        events.iter().filter(|e| e.starts_with("done")).count(),
        1,
        "{events:?}"
    );
    if events.contains(&"row 1".to_string()) {
        assert_eq!(stats.failed, 1);
    }
}

#[test]
fn the_executor_reports_a_chunk_too_old_after_the_resume_at_once() {
    let clock = Clock::new();
    let executor = Executor::start(clock, Arc::new(|_| panic!("no row may play")));
    let (reported, reports) = std::sync::mpsc::channel();
    executor.on_done(Arc::new(move |report: ExecutedReport| {
        reported.send(report).unwrap();
    }));
    executor.halt();
    let resumed_us = clock.now_us();
    executor.resume(resumed_us);
    // Long enough for its thread to be asleep, with nothing to play.
    thread::sleep(Duration::from_millis(20));
    executor.offer(chunk(6, resumed_us - 1, 5, 10.0));
    assert_eq!(
        reports.recv_timeout(Duration::from_secs(5)),
        Ok(ExecutedReport { step: 6, rows: 0 })
    );
}

#[test]
fn the_executor_counts_a_row_whose_callback_failed_as_not_played_and_leaves_it_out_of_the_report() {
    let clock = Clock::new();
    let events = Arc::new(Mutex::new(Vec::new()));
    let rows = Arc::clone(&events);
    let executor = Executor::start(
        clock,
        Arc::new(move |row: ActionRow| {
            rows.lock().unwrap().push(format!("row {}", row.index));
            if row.index == 1 {
                RowOutcome::Failed
            } else {
                RowOutcome::Played
            }
        }),
    );
    let reports = Arc::clone(&events);
    executor.on_done(Arc::new(move |report: ExecutedReport| {
        reports
            .lock()
            .unwrap()
            .push(format!("done {} {}", report.step, report.rows));
    }));

    // Captured 30 ms ahead, so every row is still to come.
    executor.offer(chunk(6, clock.now_us() + 30_000, 3, 15.0));
    wait_until("the report", || {
        events.lock().unwrap().iter().any(|e| e.starts_with("done"))
    });

    let events = events.lock().unwrap().clone();
    let stats = executor.stats();
    let handed = events.iter().filter(|e| e.starts_with("row")).count() as u64;
    // Each row was handed on or skipped as late; a loaded machine may make
    // some late, but row 1, when handed on, failed.
    assert_eq!(handed + stats.late, 3, "{events:?}");
    let failed = u64::from(events.contains(&"row 1".to_string()));
    assert_eq!(stats.failed, failed, "{events:?}");
    assert_eq!(stats.played, handed - failed, "{events:?}");
    assert_eq!(events.last().unwrap(), &format!("done 6 {}", stats.played));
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

/// The peer connection to the runtime. It answers `join` as a robot policy
/// does, listing `executed` for the robot when `takes_executed`, and keeps
/// the step and rows of every `executed` the robot sends, as the runtime
/// reads them: the wire carries every number as a double.
struct PolicyTransport {
    events: mpsc::UnboundedSender<PeerEvent>,
    takes_executed: bool,
    executed: Mutex<Vec<(u64, u64)>>,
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

    fn executed(&self) -> Vec<(u64, u64)> {
        self.executed.lock().unwrap().clone()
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
        let data = command.data.map(struct_to_value).unwrap_or(Value::Null);
        match command.r#type.as_str() {
            "join" => {
                let role = data["role"].as_str().unwrap_or_default().to_string();
                let mut commands = vec!["join", "observe", "get_robot_status"];
                if role == "robot" && self.takes_executed {
                    commands.push("executed");
                }
                let joined = json!({"role": role, "step": role == "robot", "commands": commands});
                support::reply(&self.events, &message.request_id, "joined", joined);
            }
            "executed" => {
                assert_eq!(message.kind, MessageKind::Notification as i32);
                let count = |field: &str| {
                    let value = data[field].as_f64().expect("a number");
                    assert_eq!(value.fract(), 0.0, "{field} must be an integer");
                    value as u64
                };
                let report = (count("step"), count("rows"));
                self.executed.lock().unwrap().push(report);
            }
            _ => {}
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

/// A robot on a fresh transport, with the transport's events fed to it in
/// order; not connected yet.
fn robot(config: RobotConfig, takes_executed: bool) -> (Arc<Robot>, Arc<PolicyTransport>) {
    let (tx, mut rx) = mpsc::unbounded();
    let transport = Arc::new(PolicyTransport {
        events: tx,
        takes_executed,
        executed: Mutex::new(Vec::new()),
    });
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
    (robot, transport)
}

async fn connect(robot: &Arc<Robot>) {
    tokio::time::timeout(Duration::from_secs(5), robot.connect())
        .await
        .expect("connect() must not hang")
        .unwrap();
}

fn config() -> RobotConfig {
    RobotConfig::new(API_URL, "robot-echo").with_local(true)
}

/// An `actions` message of `step`, with `rows` rows 20 ms apart from
/// `capture_time_us`.
fn actions(step: u64, capture_time_us: i64, rows: usize) -> Value {
    let chunk: Vec<Vec<f64>> = (0..rows).map(|r| vec![r as f64]).collect();
    json!({"type": "actions", "data": {
        "step": step,
        "capture_time_us": capture_time_us,
        "chunk": chunk,
        "dt_ms": 20.0,
        "names": ["j0"],
        "extra": {},
        "generate_ms": 4.0,
        "observation_age_ms": 6.0,
    }})
}

async fn wait_for(what: &str, done: impl Fn() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(5);
    while !done() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        tokio::time::sleep(Duration::from_millis(2)).await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn execute_reports_each_chunk_it_played_with_the_rows_played_not_received() {
    let (robot, transport) = robot(config(), true);
    connect(&robot).await;
    let played = Arc::new(Mutex::new(Vec::new()));
    let rows = Arc::clone(&played);
    robot.execute(move |row| rows.lock().unwrap().push((row.step(), row.index)));

    // Six rows from 70 ms ago: rows 0 to 2 are late, rows 3 to 5 play.
    let now = robot.clock().now_us();
    transport.broadcast(actions(3, now - 70_000, 6));
    wait_for("the report", || transport.executed().len() == 1).await;

    let played = played.lock().unwrap().clone();
    assert!(played.iter().all(|(step, _)| *step == 3), "{played:?}");
    assert_eq!(transport.executed()[0], (3, played.len() as u64));
    assert!(played.len() < 6, "late rows must not count: {played:?}");
    let stats = robot.playback_stats().unwrap();
    assert_eq!(stats.played as usize, played.len());
    assert_eq!(stats.played + stats.late, 6);

    // Each chunk done is reported once, in order.
    transport.broadcast(actions(4, robot.clock().now_us(), 2));
    wait_for("the second report", || transport.executed().len() == 2).await;
    assert_eq!(transport.executed()[1].0, 4);
    tokio::time::sleep(Duration::from_millis(30)).await;
    assert_eq!(transport.executed().len(), 2);
    robot.disconnect().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_row_whose_execute_callback_failed_is_not_reported_nor_counted_as_played() {
    let (robot, transport) = robot(config(), true);
    connect(&robot).await;
    let handed = Arc::new(Mutex::new(Vec::new()));
    let rows = Arc::clone(&handed);
    robot.execute(move |row| {
        rows.lock().unwrap().push(row.index);
        if row.index == 1 {
            RowOutcome::Failed
        } else {
            RowOutcome::Played
        }
    });

    // Three rows from now, 20 ms apart.
    transport.broadcast(actions(2, robot.clock().now_us(), 3));
    wait_for("the report", || transport.executed().len() == 1).await;

    let handed = handed.lock().unwrap().clone();
    let stats = robot.playback_stats().unwrap();
    let failed = u64::from(handed.contains(&1));
    assert_eq!(stats.failed, failed, "{handed:?}");
    assert_eq!(stats.played, handed.len() as u64 - failed, "{handed:?}");
    assert_eq!(stats.played + stats.failed + stats.late, 3);
    assert_eq!(transport.executed()[0], (2, stats.played));
    robot.disconnect().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn without_auto_executed_the_robot_reports_itself_for_the_newest_chunk() {
    let (robot, transport) = robot(config().with_auto_executed(false), true);
    assert!(matches!(
        robot.executed(1),
        Err(ExecutedError::NotConnected)
    ));
    connect(&robot).await;
    assert!(matches!(robot.executed(1), Err(ExecutedError::NoActions)));

    let received = Arc::new(Mutex::new(Vec::new()));
    let seen = Arc::clone(&received);
    robot.on_actions(move |a| seen.lock().unwrap().push(a.step));
    robot.execute(|_| {});
    transport.broadcast(actions(8, robot.clock().now_us(), 2));
    wait_for("the chunk", || received.lock().unwrap().len() == 1).await;
    wait_for("its rows", || {
        let stats = robot.playback_stats().unwrap();
        stats.played + stats.late == 2
    })
    .await;
    tokio::time::sleep(Duration::from_millis(30)).await;
    assert!(
        transport.executed().is_empty(),
        "{:?}",
        transport.executed()
    );

    // The robot played one of the two rows itself.
    assert_eq!(
        robot.executed(1).unwrap(),
        ExecutedReport { step: 8, rows: 1 }
    );
    wait_for("the report", || transport.executed().len() == 1).await;
    assert_eq!(transport.executed()[0], (8, 1));

    robot.disconnect().await;
    assert!(matches!(
        robot.executed(1),
        Err(ExecutedError::NotConnected)
    ));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_robot_that_plays_its_chunks_itself_reports_them_with_the_default_config() {
    // No execute(): the robot takes each chunk from on_actions, plays it its
    // own way (a simulator, a controller handed the whole chunk) and reports
    // the rows it played.
    let (robot, transport) = robot(config(), true);
    connect(&robot).await;
    let received = Arc::new(Mutex::new(Vec::new()));
    let seen = Arc::clone(&received);
    robot.on_actions(move |a| seen.lock().unwrap().push(a.step));
    transport.broadcast(actions(5, robot.clock().now_us(), 4));
    wait_for("the chunk", || received.lock().unwrap().len() == 1).await;
    tokio::time::sleep(Duration::from_millis(30)).await;
    assert!(
        transport.executed().is_empty(),
        "nothing reports on its own"
    );

    assert_eq!(
        robot.executed(3).unwrap(),
        ExecutedReport { step: 5, rows: 3 }
    );
    wait_for("the report", || transport.executed().len() == 1).await;
    assert_eq!(transport.executed()[0], (5, 3));
    robot.disconnect().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_robot_whose_chunks_execute_plays_may_not_report_them_again() {
    let (robot, transport) = robot(config(), true);
    connect(&robot).await;
    robot.execute(|_| {});
    transport.broadcast(actions(2, robot.clock().now_us(), 1));
    wait_for("execute's own report", || transport.executed().len() == 1).await;

    assert!(matches!(
        robot.executed(1),
        Err(ExecutedError::ExecuteReports)
    ));
    tokio::time::sleep(Duration::from_millis(30)).await;
    assert_eq!(transport.executed().len(), 1, "no second report");
    robot.disconnect().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_model_that_takes_no_executed_gets_no_report() {
    let (robot, transport) = robot(config(), false);
    connect(&robot).await;
    let received = Arc::new(Mutex::new(Vec::new()));
    let seen = Arc::clone(&received);
    robot.on_actions(move |a| seen.lock().unwrap().push(a.step));
    transport.broadcast(actions(1, robot.clock().now_us(), 1));
    wait_for("the chunk", || received.lock().unwrap().len() == 1).await;
    match robot.executed(1) {
        Err(ExecutedError::NotAllowed { role, allowed }) => {
            assert_eq!(role, "robot");
            assert!(!allowed.contains(&"executed".to_string()));
        }
        other => panic!("expected NotAllowed, got {other:?}"),
    }
    tokio::time::sleep(Duration::from_millis(30)).await;
    assert!(transport.executed().is_empty());
    robot.disconnect().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_halted_robot_plays_nothing_until_a_chunk_of_a_capture_taken_since_the_resume() {
    let (robot, transport) = robot(config(), true);
    connect(&robot).await;
    let holds = Arc::new(Mutex::new(Vec::new()));
    let heard = Arc::clone(&holds);
    robot.on_hold(move |hold| heard.lock().unwrap().push((hold.reason, hold.detail)));
    let received = Arc::new(Mutex::new(Vec::new()));
    let seen = Arc::clone(&received);
    robot.on_actions(move |a| seen.lock().unwrap().push(a.step));
    let played = Arc::new(Mutex::new(Vec::new()));
    let rows = Arc::clone(&played);
    robot.execute(move |row| rows.lock().unwrap().push(row.step()));

    // Two seconds of rows, halted after the first few.
    transport.broadcast(actions(3, robot.clock().now_us(), 100));
    wait_for("some rows", || played.lock().unwrap().len() > 2).await;
    assert!(!robot.halted());
    assert!(robot.halt(Some("operator".into()), Some(Duration::from_secs(5))));
    let rows = played.lock().unwrap().len();
    assert!(robot.halted());
    wait_for("the hold", || !holds.lock().unwrap().is_empty()).await;
    assert_eq!(robot.held().unwrap().reason, HoldReason::Halted);

    // The robot is connected still, and hears the policy.
    transport.broadcast(actions(4, robot.clock().now_us(), 100));
    wait_for("the chunk", || *received.lock().unwrap() == [3, 4]).await;
    tokio::time::sleep(Duration::from_millis(60)).await;
    assert_eq!(played.lock().unwrap().len(), rows);
    assert!(
        transport.executed().is_empty(),
        "{:?}",
        transport.executed()
    );
    assert_eq!(robot.held().unwrap().reason, HoldReason::Halted);

    let before = robot.clock().now_us();
    tokio::time::sleep(Duration::from_millis(5)).await;
    assert!(robot.resume());
    assert!(!robot.halted());
    wait_for("the report", || transport.executed() == [(4, 0)]).await;
    // One computed from before the resume neither plays nor ends the hold.
    transport.broadcast(actions(5, before, 100));
    wait_for("its report", || transport.executed() == [(4, 0), (5, 0)]).await;
    assert_eq!(robot.held().unwrap().reason, HoldReason::Halted);
    assert_eq!(played.lock().unwrap().len(), rows);

    transport.broadcast(actions(6, robot.clock().now_us(), 2));
    wait_for("the last report", || transport.executed().len() == 3).await;
    assert_eq!(robot.held(), None);
    assert!(played.lock().unwrap()[rows..].iter().all(|&step| step == 6));
    assert_eq!(
        *holds.lock().unwrap(),
        [(HoldReason::Halted, Some("operator".into()))]
    );
    assert!(!robot.resume(), "it is not halted any more");
    robot.disconnect().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_robot_halted_before_its_callback_and_its_connection_starts_halted() {
    let (robot, transport) = robot(config(), true);
    // Nothing plays yet, so nothing is in flight.
    assert!(robot.halt(None, Some(Duration::ZERO)));
    let played = Arc::new(Mutex::new(0));
    let rows = Arc::clone(&played);
    robot.execute(move |_| *rows.lock().unwrap() += 1);
    let received = Arc::new(Mutex::new(0));
    let seen = Arc::clone(&received);
    robot.on_actions(move |_| *seen.lock().unwrap() += 1);
    connect(&robot).await;
    assert!(robot.halted());
    transport.broadcast(actions(0, robot.clock().now_us(), 50));
    wait_for("the chunk", || *received.lock().unwrap() == 1).await;
    tokio::time::sleep(Duration::from_millis(60)).await;
    assert_eq!(*played.lock().unwrap(), 0);

    // A connection after it is halted too.
    robot.disconnect().await;
    connect(&robot).await;
    assert!(robot.halted());
    transport.broadcast(actions(0, robot.clock().now_us(), 50));
    wait_for("the chunk", || *received.lock().unwrap() == 2).await;
    tokio::time::sleep(Duration::from_millis(60)).await;
    assert_eq!(*played.lock().unwrap(), 0);

    robot.resume();
    transport.broadcast(actions(1, robot.clock().now_us(), 50));
    wait_for("a row", || *played.lock().unwrap() > 0).await;
    robot.disconnect().await;
}
