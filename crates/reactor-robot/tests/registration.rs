//! What a [`Robot`] registers: a reader per camera and one for its state,
//! checked against the model as it connects, and the model's fields, sent at
//! every connect and at once while connected.
//!
//! The runtime is played in-process: [`Runtime`] answers the HTTP API and the
//! signaling of one session of a model with two cameras, `scene` and `wrist`,
//! and [`Connection`] answers the channels as a robot policy does. The robot's
//! role may set `task` and `speed`; the model refuses any `speed` but a
//! number. Everything that reaches the model is logged, in order.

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
use reactor_core::protocol::wire::struct_convert::{struct_to_value, value_to_struct};
use reactor_core::protocol::wire::v1::common::{Error as WireError, MessageKind};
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
    CameraFrame, CommandError, FutureError, Robot, RobotConfig, RobotError, RunError, SetError,
};
use serde_json::{json, Value};

const API_URL: &str = "http://localhost:8080";

/// The commands the model lets the robot send.
const ROBOT_COMMANDS: [&str; 4] = ["join", "observe", "set_task", "set_speed"];

struct Runtime;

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
        let transport = "/sessions/sess_1/transport/webrtc";
        match (req.method, path) {
            (Method::Post, "/start_session") => ok(json!({
                "session_id": "sess_1",
                "state": "ACTIVE",
                "selected_transport": {"protocol": "webrtc", "version": "1.0"},
                "capabilities": {"protocol_version": "1.0", "emission_fps": 50.0, "tracks": [
                    {"name": "scene", "kind": "video", "direction": "sendonly"},
                    {"name": "wrist", "kind": "video", "direction": "sendonly"},
                    {"name": "scene_view", "kind": "video", "direction": "recvonly"},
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
                "runtime: no route for {:?} {}",
                req.method, req.url
            ))),
        }
    }
}

/// The robot's peer connection, with the runtime's end of its channels.
struct Connection {
    events: mpsc::UnboundedSender<PeerEvent>,
    /// What reached the model, in order: `join`, `set_<field> <data>`,
    /// `publish <camera>`, `observe`.
    log: Mutex<Vec<String>>,
    /// The stamp of each frame the encoder took, by camera.
    frames: Mutex<Vec<(String, i64)>>,
    /// The command whose next answer is held until [`Connection::release`].
    hold: Mutex<Option<String>>,
    /// The answer held, by its request id.
    held: Mutex<Option<(String, Option<data_server_message::Payload>)>>,
}

impl Connection {
    fn log(&self) -> Vec<String> {
        self.log.lock().unwrap().clone()
    }

    /// Holds the model's answer to the next `command`, until released.
    fn hold(&self, command: &str) {
        *self.hold.lock().unwrap() = Some(command.to_string());
    }

    /// Sends the answer held, if any.
    fn release(&self) {
        if let Some((request_id, reply)) = self.held.lock().unwrap().take() {
            self.respond(request_id, reply);
        }
    }

    /// Waits until `entry` reached the model.
    async fn reached(&self, entry: &str) {
        within(async {
            while !self.log().iter().any(|e| e == entry) {
                tokio::time::sleep(Duration::from_millis(2)).await;
            }
        })
        .await;
    }

    fn respond(&self, request_id: String, payload: Option<data_server_message::Payload>) {
        let encoded = DataServerMessage {
            request_id,
            kind: MessageKind::Response as i32,
            payload,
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
        let entry = if kind.starts_with("set_") {
            format!("{kind} {data}")
        } else {
            kind.to_string()
        };
        self.log.lock().unwrap().push(entry);
        let reply = match kind {
            "join" => Some(data_server_message::Payload::Message(ModelMessage {
                r#type: "joined".into(),
                data: value_to_struct(json!({
                    "role": data["role"],
                    "step": true,
                    "commands": ROBOT_COMMANDS,
                })),
            })),
            "set_speed" if !data["speed"].is_number() => {
                Some(data_server_message::Payload::Error(WireError {
                    code: "invalid_input".into(),
                    message: "speed must be a number".into(),
                    ..Default::default()
                }))
            }
            _ => None,
        };
        let mut hold = self.hold.lock().unwrap();
        if hold.as_deref() == Some(kind) {
            hold.take();
            *self.held.lock().unwrap() = Some((message.request_id, reply));
            return Ok(());
        }
        drop(hold);
        self.respond(message.request_id, reply);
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
        track: &str,
        _: &[u8],
        _: u32,
        _: u32,
        _: &[u8],
        capture_time_us: i64,
    ) {
        self.frames
            .lock()
            .unwrap()
            .push((track.to_string(), capture_time_us));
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

/// A robot with `config` on an in-process runtime, and its connection.
fn robot(config: RobotConfig) -> (Arc<Robot>, Arc<Connection>) {
    let (tx, mut rx) = mpsc::unbounded();
    let connection = Arc::new(Connection {
        events: tx,
        log: Mutex::default(),
        frames: Mutex::default(),
        hold: Mutex::default(),
        held: Mutex::default(),
    });
    let deps = ReactorDeps {
        http: Arc::new(Runtime) as SharedHttp,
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
    (robot, connection)
}

fn config() -> RobotConfig {
    RobotConfig::new(API_URL, "robot-echo").with_local(true)
}

/// A 2x2 RGB8 frame.
fn frame() -> CameraFrame {
    CameraFrame::rgb8(2, 2, vec![9; 12])
}

async fn within<T>(future: impl std::future::Future<Output = T>) -> T {
    tokio::time::timeout(Duration::from_secs(5), future)
        .await
        .expect("must not hang")
}

#[tokio::test(flavor = "multi_thread")]
async fn a_reader_for_a_camera_the_model_lacks_fails_the_connect_naming_its_cameras() {
    let (robot, connection) = robot(config());
    robot.camera("scene", || Some(frame()));
    robot.camera("elbow", || Some(frame()));

    let error = within(robot.connect()).await.unwrap_err();
    assert!(
        matches!(&error, RobotError::UnknownCamera { camera, available }
            if camera == "elbow" && available == &["scene", "wrist"]),
        "{error:?}"
    );
    assert_eq!(
        error.to_string(),
        r#"the model has no camera "elbow"; its cameras are ["scene", "wrist"]"#
    );
    assert!(!error.recoverable(), "retrying would not fix it");
    assert!(robot.session_id().is_none(), "the robot is disconnected");
    assert!(
        connection.log().iter().all(|e| !e.starts_with("publish")),
        "nothing is published: {:?}",
        connection.log()
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_reader_for_a_camera_the_robot_does_not_publish_fails_the_connect() {
    let (robot, _) = robot(config().with_cameras(["scene"]));
    robot.camera("wrist", || Some(frame()));

    let error = within(robot.connect()).await.unwrap_err();
    assert!(
        matches!(&error, RobotError::CameraNotPublished { camera, published }
            if camera == "wrist" && published == &["scene"]),
        "{error:?}"
    );
    assert!(error
        .to_string()
        .contains("add it to the cameras to publish"));
}

#[tokio::test(flavor = "multi_thread")]
async fn fields_set_before_the_connect_are_sent_after_the_join_and_before_any_camera() {
    let (robot, connection) = robot(config());
    robot.camera("scene", || Some(frame()));
    robot.state(|| Some(json!({"q": [0.5]})));
    within(robot.set([("task", json!("pick the cube")), ("speed", json!(0.5))]))
        .await
        .unwrap();
    assert!(
        connection.log().is_empty(),
        "nothing is sent before connect"
    );

    within(robot.connect()).await.unwrap();
    assert_eq!(
        connection.log(),
        [
            "join",
            r#"set_task {"task":"pick the cube"}"#,
            r#"set_speed {"speed":0.5}"#,
            "publish scene",
            "publish wrist",
        ]
    );
    assert_eq!(robot.reader_cameras(), ["scene"]);

    // Set while connected: sent at once, and kept for the next connect.
    within(robot.set([("task", json!("place it"))]))
        .await
        .unwrap();
    assert_eq!(
        connection.log().last().unwrap(),
        r#"set_task {"task":"place it"}"#
    );
    assert_eq!(
        robot.fields(),
        [
            ("task".to_string(), json!("place it")),
            ("speed".to_string(), json!(0.5)),
        ]
    );
    robot.disconnect().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_field_the_role_may_not_set_or_the_model_refuses_fails() {
    let (robot, connection) = robot(config());
    within(robot.set([("color", json!("red"))])).await.unwrap();
    let error = within(robot.connect()).await.unwrap_err();
    match &error {
        RobotError::Set(SetError::Command {
            field,
            source: CommandError::NotAllowed { command, .. },
        }) => {
            assert_eq!(field, "color");
            assert_eq!(command, "set_color");
        }
        other => panic!("expected a field not allowed, got {other:?}"),
    }
    assert!(error.to_string().starts_with(r#"could not set "color""#));
    assert!(!error.recoverable());
    assert!(
        connection.log().iter().all(|e| !e.starts_with("set_color")),
        "a command the role may not send never leaves"
    );

    // Connected, a field the model refuses fails the set, and is kept.
    let (robot, _) = self::robot(config());
    within(robot.connect()).await.unwrap();
    let error = within(robot.set([("speed", json!("fast"))]))
        .await
        .unwrap_err();
    assert!(
        matches!(&error, SetError::Command { field, source: CommandError::Core(_) } if field == "speed"),
        "{error:?}"
    );
    assert!(matches!(
        within(robot.set([("", json!(1))])).await,
        Err(SetError::EmptyName)
    ));
    assert_eq!(robot.fields(), [("speed".to_string(), json!("fast"))]);
    robot.disconnect().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn the_registered_readers_are_what_a_run_reads() {
    let (robot, connection) = robot(config());
    robot.camera("scene", || Some(frame()));
    robot.try_camera("wrist", || Err("the driver lost the camera".into()));
    robot.state(|| Some(json!({"q": [0.5]})));
    within(robot.connect()).await.unwrap();

    let handle = robot.start(Some(100.0)).unwrap();
    let deadline = Instant::now() + Duration::from_secs(10);
    while connection.log().iter().filter(|e| *e == "observe").count() < 5 {
        assert!(Instant::now() < deadline, "the run must send");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    robot.stop();
    let stats = tokio::task::spawn_blocking(move || handle.wait())
        .await
        .unwrap();
    assert_eq!(robot.last_run().unwrap().stats().ticks, stats.ticks);
    let wrist = &stats.readers[1];
    assert!(wrist.failed > 0 && wrist.read == 0, "{wrist:?}");
    assert!(stats.readers[0].read > 0);
    assert!(stats.readers[2].read > 0);
    tokio::time::sleep(Duration::from_millis(50)).await;
    let frames = connection.frames.lock().unwrap().clone();
    assert!(!frames.is_empty());
    assert!(frames.iter().all(|(track, _)| track == "scene"));

    // A reader registered once connected is checked as the run starts.
    robot.camera("elbow", || Some(frame()));
    assert!(matches!(
        robot.start(Some(100.0)),
        Err(RunError::UnknownCamera { camera, .. }) if camera == "elbow"
    ));
    robot.disconnect().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn concurrent_sets_reach_the_model_in_the_order_they_were_called() {
    let (robot, connection) = robot(config());
    within(robot.connect()).await.unwrap();
    connection.hold("set_task");
    let first = robot.set([("task", json!("pick"))]);
    let second = robot.set([("speed", json!(1.0))]);
    let third = robot.set([("task", json!("place"))]);
    // Driven last to first: the order of the calls is what counts.
    let third = tokio::spawn(third);
    let second = tokio::spawn(second);
    let first = tokio::spawn(first);
    connection.reached(r#"set_task {"task":"pick"}"#).await;
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(
        connection.log().last().unwrap(),
        r#"set_task {"task":"pick"}"#,
        "no set goes before the one called first is done"
    );

    connection.release();
    for set in [first, second, third] {
        within(set).await.unwrap().unwrap();
    }
    let sets: Vec<String> = connection
        .log()
        .into_iter()
        .filter(|e| e.starts_with("set_"))
        .collect();
    assert_eq!(
        sets,
        [
            r#"set_task {"task":"pick"}"#,
            r#"set_speed {"speed":1.0}"#,
            r#"set_task {"task":"place"}"#,
        ]
    );
    robot.disconnect().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_set_racing_the_connect_goes_after_the_fields_the_connect_sends() {
    let (robot, connection) = robot(config());
    within(robot.set([("speed", json!(0.5)), ("task", json!("pick"))]))
        .await
        .unwrap();
    connection.hold("set_speed");
    let connecting = tokio::spawn(robot.connect());
    // The connect read the fields, and holds on the first of them.
    connection.reached(r#"set_speed {"speed":0.5}"#).await;
    let racing = tokio::spawn(robot.set([("task", json!("place"))]));
    tokio::time::sleep(Duration::from_millis(50)).await;

    connection.release();
    within(connecting).await.unwrap().unwrap();
    within(racing).await.unwrap().unwrap();
    let sets: Vec<String> = connection
        .log()
        .into_iter()
        .filter(|e| e.starts_with("set_"))
        .collect();
    assert_eq!(
        sets,
        [
            r#"set_speed {"speed":0.5}"#,
            r#"set_task {"task":"pick"}"#,
            r#"set_task {"task":"place"}"#,
        ],
        "the connect sends what it read, then the set: the model ends with the newest value"
    );
    robot.disconnect().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn cancelling_a_set_ends_its_wait_and_sends_no_field_after_the_one_in_flight() {
    let (robot, connection) = robot(config());
    within(robot.connect()).await.unwrap();
    connection.hold("set_task");
    let set = robot.set([("task", json!("pick")), ("speed", json!(1.0))]);
    let cancel = set.cancel_token();
    let setting = tokio::spawn(set);
    connection.reached(r#"set_task {"task":"pick"}"#).await;

    cancel.cancel();
    let outcome = within(setting).await.unwrap();
    assert!(
        matches!(outcome, Err(SetError::Future(FutureError::Cancelled))),
        "{outcome:?}"
    );
    connection.release();
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(
        connection.log().iter().all(|e| !e.starts_with("set_speed")),
        "{:?}",
        connection.log()
    );
    assert_eq!(
        robot.fields(),
        [
            ("task".to_string(), json!("pick")),
            ("speed".to_string(), json!(1.0)),
        ],
        "the fields stay recorded"
    );
    // The next set goes once the cancelled one is done.
    within(robot.set([("speed", json!(2.0))])).await.unwrap();
    robot.disconnect().await;
}
