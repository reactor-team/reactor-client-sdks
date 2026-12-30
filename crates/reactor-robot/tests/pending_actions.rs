//! [`Robot::send`] returns the [`PendingActions`] of its capture: the first
//! actions whose stamp is the capture's, awaited or blocked on, and freed by
//! a cancel.
//!
//! The runtime is played in-process: [`LocalRuntime`] answers the local HTTP
//! API and the WebRTC signaling, and [`PolicyTransport`] stands in for the
//! peer connection. The test plays the model's side of the data channel,
//! answering captures with `actions` and `actions_failed` as the runtime
//! broadcasts them.

mod support;

use std::sync::{Arc, Mutex};
use std::time::Duration;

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
    Actions, ActionsFailed, Capture, CaptureError, FutureError, Image, PendingActions,
    PendingError, Robot, RobotConfig, SendError, SendObservationError,
};
use serde_json::{json, Value};

const API_URL: &str = "http://localhost:8080";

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

/// The peer connection to the runtime.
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

/// A connected robot on the transport, with the transport's events fed to
/// it in order.
async fn connected() -> (Arc<Robot>, Arc<PolicyTransport>) {
    let (tx, mut rx) = mpsc::unbounded();
    let transport = Arc::new(PolicyTransport { events: tx });
    let deps = reactor_core::reactor::ReactorDeps {
        http: Arc::new(LocalRuntime) as SharedHttp,
        auth: Arc::new(StaticAuth(None)) as SharedAuth,
        platform: Arc::new(TokioPlatform) as SharedPlatform,
        peer: transport.clone() as SharedPeer,
    };
    let robot = Arc::new(Robot::new(
        deps,
        RobotConfig::new(API_URL, "robot-echo").with_local(true),
    ));
    let client = robot.reactor().clone();
    tokio::spawn(async move {
        while let Some(event) = rx.next().await {
            client.handle_peer_event(event).await;
        }
    });
    tokio::time::timeout(Duration::from_secs(5), robot.connect())
        .await
        .expect("connect() must not hang")
        .unwrap();
    (robot, transport)
}

/// The `actions` message of step `step`, answering the capture stamped
/// `capture_time_us`.
fn actions(step: u64, capture_time_us: i64) -> Value {
    json!({"type": "actions", "data": {
        "step": step,
        "capture_time_us": capture_time_us,
        "chunk": [[step as f64, 0.5]],
        "dt_ms": 20.0,
        "generate_ms": 4.0,
        "observation_age_ms": 6.0,
    }})
}

/// Sends a capture stamped `capture_time_us`, holding the robot's state.
fn send(robot: &Robot, capture_time_us: i64) -> PendingActions {
    let mut capture = Capture::at(capture_time_us).unwrap();
    capture.state(json!({"q": [0.0]})).unwrap();
    robot.send(capture).unwrap()
}

/// What reached [`Robot::on_actions`], by step.
fn record(robot: &Robot) -> Arc<Mutex<Vec<u64>>> {
    let steps = Arc::new(Mutex::new(Vec::new()));
    let seen = Arc::clone(&steps);
    robot.on_actions(move |a: Actions| seen.lock().unwrap().push(a.step));
    steps
}

const WAIT: Duration = Duration::from_secs(5);

#[tokio::test(flavor = "multi_thread")]
async fn result_gives_the_first_actions_of_that_capture_and_skips_the_older_ones() {
    let (robot, transport) = connected().await;
    let steps = record(&robot);
    let first = send(&robot, 1_000);
    let second = send(&robot, 2_000);
    let third = send(&robot, 3_000);
    assert_eq!(second.capture_time_us(), 2_000);
    assert_eq!(robot.waiting_captures(), 3);

    // The model steps on the second capture, twice over: only the first
    // answer counts.
    transport.broadcast(actions(0, 2_000));
    transport.broadcast(actions(1, 2_000));
    let answered = tokio::task::spawn_blocking(move || second.result(Some(WAIT)))
        .await
        .unwrap()
        .unwrap();
    assert_eq!((answered.step, answered.capture_time_us), (0, 2_000));
    assert_eq!(
        first.result(Some(WAIT)),
        Err(PendingError::Skipped {
            capture_time_us: 1_000,
            answered_capture_time_us: 2_000
        })
    );
    assert!(!third.done());
    assert_eq!(robot.waiting_captures(), 1);

    // Awaited from async code, the same.
    transport.broadcast(actions(2, 3_000));
    let answered = tokio::time::timeout(WAIT, third).await.unwrap().unwrap();
    assert_eq!((answered.step, answered.capture_time_us), (2, 3_000));
    assert_eq!(robot.waiting_captures(), 0);

    // Every answer reached the callback all the same.
    support_wait(|| steps.lock().unwrap().len() == 3).await;
    assert_eq!(*steps.lock().unwrap(), [0, 1, 2]);
    robot.disconnect().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn send_does_not_wait_and_a_timed_out_result_can_wait_again() {
    let (robot, transport) = connected().await;
    let pending = send(&robot, 5_000);
    assert_eq!(
        pending.result(Some(Duration::from_millis(20))),
        Err(PendingError::Future(FutureError::TimedOut(
            Duration::from_millis(20)
        )))
    );
    transport.broadcast(actions(0, 5_000));
    let answered = tokio::task::spawn_blocking(move || pending.result(Some(WAIT)))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(answered.capture_time_us, 5_000);
    robot.disconnect().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn cancel_frees_the_capture_and_its_actions_still_reach_the_callback() {
    let (robot, transport) = connected().await;
    let steps = record(&robot);
    let pending = send(&robot, 7_000);
    assert_eq!(robot.waiting_captures(), 1);
    assert!(pending.cancel());
    assert!(pending.cancelled());
    assert_eq!(robot.waiting_captures(), 0);

    transport.broadcast(actions(0, 7_000));
    support_wait(|| steps.lock().unwrap().len() == 1).await;
    assert_eq!(
        pending.result(Some(Duration::ZERO)),
        Err(PendingError::Future(FutureError::Cancelled))
    );

    // Dropping one frees it as well.
    drop(send(&robot, 8_000));
    assert_eq!(robot.waiting_captures(), 0);
    robot.disconnect().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_failed_step_and_a_disconnect_end_the_wait_with_why() {
    let (robot, transport) = connected().await;
    let failed = send(&robot, 9_000);
    let waiting = send(&robot, 10_000);
    transport.broadcast(json!({"type": "actions_failed", "data": {
        "step": 4, "capture_time_us": 9_000, "reason": "RuntimeError: boom",
    }}));
    assert_eq!(
        tokio::time::timeout(WAIT, failed).await.unwrap(),
        Err(PendingError::Failed(ActionsFailed {
            step: 4,
            capture_time_us: 9_000,
            reason: "RuntimeError: boom".into(),
        }))
    );

    robot.disconnect().await;
    assert_eq!(
        tokio::time::timeout(WAIT, waiting).await.unwrap(),
        Err(PendingError::Disconnected)
    );
    assert_eq!(robot.waiting_captures(), 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn send_observation_sends_one_capture_and_waits_like_send() {
    let (robot, transport) = connected().await;
    let before = robot.clock().now_us();
    let pixels = [0u8; 2 * 2 * 3];
    let pending = robot
        .send_observation(
            [("scene", Image::rgb8(2, 2, &pixels))],
            Some(json!({"q": [0.5]})),
        )
        .unwrap();
    assert!(pending.capture_time_us() >= before);
    assert_eq!(robot.waiting_captures(), 1);

    transport.broadcast(actions(0, pending.capture_time_us()));
    let stamp = pending.capture_time_us();
    let answered = tokio::task::spawn_blocking(move || pending.result(Some(WAIT)))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(answered.capture_time_us, stamp);

    // A refused part sends nothing.
    assert!(matches!(
        robot.send_observation([], Some(json!([1]))),
        Err(SendObservationError::Capture(
            CaptureError::StateNotObject { .. }
        ))
    ));
    assert!(matches!(
        robot.send_observation([("wrist", Image::rgb8(2, 2, &pixels))], None),
        Err(SendObservationError::Send(SendError::UnknownCamera { .. }))
    ));
    assert_eq!(robot.waiting_captures(), 0);
    robot.disconnect().await;
}

async fn support_wait(done: impl Fn() -> bool) {
    let deadline = tokio::time::Instant::now() + WAIT;
    while !done() {
        assert!(tokio::time::Instant::now() < deadline, "timed out");
        tokio::time::sleep(Duration::from_millis(2)).await;
    }
}
