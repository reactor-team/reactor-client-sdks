//! A [`Robot`] sending captures to a local model that logs what it receives.
//!
//! The runtime is played in-process: [`LocalRuntime`] answers the local HTTP
//! API and the WebRTC signaling, and [`LoggingTransport`] stands in for the
//! peer connection. It answers the control channel as the runtime does, and
//! logs each frame the camera encoders take, with its capture time and its
//! metadata, and each message on the data channel, as the runtime decodes it.

mod support;

use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use futures::channel::mpsc;
use futures::StreamExt;
use prost::Message as _;
use reactor_core::error::CoreError;
use reactor_core::http::{HttpClient, HttpRequest, HttpResponse, Method, StaticAuth};
use reactor_core::peer::{PeerConnectionState, PeerEvent, PeerTransport, PreparedOffer};
use reactor_core::protocol::session::TrackCapability;
use reactor_core::protocol::webrtc::IceServer;
use reactor_core::protocol::wire::struct_convert::struct_to_value;
use reactor_core::protocol::wire::v1::common::{Error as WireError, MessageKind};
use reactor_core::protocol::wire::v1::control::{
    control_client_message, control_server_message, ControlClientMessage, ControlServerMessage,
};
use reactor_core::protocol::wire::v1::data::{data_client_message, DataClientMessage};
use reactor_core::protocol::wire::v1::track::PublishTrackResponse;
use reactor_core::runtime::Platform;
use reactor_core::state::ReactorStatus;
use reactor_core::{BoxFut, SharedAuth, SharedHttp, SharedPeer, SharedPlatform};
use reactor_robot::{Image, Robot, RobotConfig, SendError, FRAME_QUEUE_DEPTH};
use serde_json::{json, Value};

const API_URL: &str = "http://localhost:8080";
const MODEL: &str = "robot-echo";
const W: u32 = 4;
const H: u32 = 2;

/// A local runtime's HTTP API and signaling, serving one session of a model
/// with two cameras in and a picture out.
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
                    {"name": "main_video", "kind": "video", "direction": "recvonly"},
                    {"name": "scene", "kind": "video", "direction": "sendonly"},
                    {"name": "wrist", "kind": "video", "direction": "sendonly"},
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

/// A frame as a camera encoder took it.
#[derive(Debug, Clone, PartialEq)]
struct ReceivedFrame {
    track: String,
    /// The frame's own capture time, if it had one.
    capture_time_us: Option<i64>,
    metadata: Vec<u8>,
    bgra: Vec<u8>,
}

/// A command on the data channel, as the runtime decodes it.
#[derive(Debug, Clone, PartialEq)]
struct ReceivedCommand {
    kind: i32,
    request_id: String,
    command: String,
    data: Value,
}

/// The peer connection to the runtime, logging what reaches the runtime.
struct LoggingTransport {
    events: mpsc::UnboundedSender<PeerEvent>,
    frames: Mutex<Vec<ReceivedFrame>>,
    commands: Mutex<Vec<ReceivedCommand>>,
    /// The fields the model declares its state with, by name, when it does.
    state_fields: Mutex<Option<Value>>,
    /// While set, the model refuses to send its schema.
    refuse_schema: std::sync::atomic::AtomicBool,
    /// Whether `joined` leaves `observe` out of the robot's commands.
    no_observe: std::sync::atomic::AtomicBool,
    /// While set, every camera encoder stalls on the frame it takes.
    stalled: Mutex<bool>,
    unstalled: Condvar,
    /// While set, the data channel refuses every message.
    refuse_data: std::sync::atomic::AtomicBool,
    /// The largest data-channel message, when set lower than the default.
    max_bytes: std::sync::atomic::AtomicUsize,
    /// Connections prepared so far: the first is 1.
    prepared: std::sync::atomic::AtomicUsize,
    /// For each frame encoded, in order, the connection it was encoded on.
    encoded_on: Mutex<Vec<usize>>,
    /// The stamps of the frames an encoder took, in order, as it takes each
    /// and before it stalls on it.
    entered: Mutex<Vec<Option<i64>>>,
}

impl LoggingTransport {
    fn new(events: mpsc::UnboundedSender<PeerEvent>) -> Self {
        Self {
            events,
            frames: Mutex::default(),
            commands: Mutex::default(),
            state_fields: Mutex::default(),
            refuse_schema: std::sync::atomic::AtomicBool::new(false),
            no_observe: std::sync::atomic::AtomicBool::new(false),
            stalled: Mutex::new(false),
            unstalled: Condvar::new(),
            refuse_data: std::sync::atomic::AtomicBool::new(false),
            max_bytes: std::sync::atomic::AtomicUsize::new(0),
            prepared: std::sync::atomic::AtomicUsize::new(0),
            encoded_on: Mutex::default(),
            entered: Mutex::default(),
        }
    }

    fn stall(&self, stalled: bool) {
        *self.stalled.lock().unwrap() = stalled;
        self.unstalled.notify_all();
    }

    fn encode(&self, frame: ReceivedFrame) {
        self.entered.lock().unwrap().push(frame.capture_time_us);
        let mut stalled = self.stalled.lock().unwrap();
        while *stalled {
            stalled = self.unstalled.wait(stalled).unwrap();
        }
        drop(stalled);
        let connection = self.prepared.load(std::sync::atomic::Ordering::SeqCst);
        self.encoded_on.lock().unwrap().push(connection);
        self.frames.lock().unwrap().push(frame);
    }

    fn frames(&self) -> Vec<ReceivedFrame> {
        self.frames.lock().unwrap().clone()
    }

    /// Waits until an encoder took the frame stamped `stamp`.
    async fn wait_until_encode_entered(&self, stamp: i64) {
        wait_for("an encoder to take the frame", || {
            self.entered.lock().unwrap().contains(&Some(stamp))
        })
        .await;
    }

    fn prepared_count(&self) -> usize {
        self.prepared.load(std::sync::atomic::Ordering::SeqCst)
    }

    fn commands(&self) -> Vec<ReceivedCommand> {
        self.commands.lock().unwrap().clone()
    }
}

#[reactor_core::async_trait]
impl PeerTransport for LoggingTransport {
    async fn prepare(
        &self,
        _: &[IceServer],
        _: &[TrackCapability],
    ) -> Result<PreparedOffer, CoreError> {
        self.prepared
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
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

    fn max_message_bytes(&self) -> usize {
        match self.max_bytes.load(std::sync::atomic::Ordering::SeqCst) {
            0 => reactor_core::protocol::DEFAULT_MAX_MESSAGE_BYTES,
            max => max,
        }
    }

    fn send_data(&self, payload: &[u8], binary: bool) -> Result<(), CoreError> {
        assert!(binary, "data-channel messages are protobuf");
        let observe = !self.no_observe.load(std::sync::atomic::Ordering::SeqCst);
        let commands = |role: &str| {
            let mut commands = support::commands_of(role);
            if !observe {
                commands.retain(|c| *c != "observe");
            }
            commands
        };
        if support::answer_join_with(&self.events, payload, commands) {
            return Ok(());
        }
        if self.refuse_data.load(std::sync::atomic::Ordering::SeqCst)
            && DataClientMessage::decode(payload)
                .ok()
                .and_then(|m| m.payload)
                .is_some_and(|p| matches!(p, data_client_message::Payload::Command(ref c) if c.r#type == "observe"))
        {
            return Err(CoreError::Peer("data channel closed".into()));
        }
        let message = DataClientMessage::decode(payload).expect("a data message");
        if let Some(data_client_message::Payload::Command(command)) = message.payload {
            self.commands.lock().unwrap().push(ReceivedCommand {
                kind: message.kind,
                request_id: message.request_id,
                command: command.r#type,
                data: command.data.map(struct_to_value).unwrap_or(Value::Null),
            });
        }
        Ok(())
    }

    fn send_control(&self, payload: &[u8]) -> Result<(), CoreError> {
        let message = ControlClientMessage::decode(payload).expect("a control message");
        if matches!(
            message.payload,
            Some(control_client_message::Payload::RequestSchema(_))
        ) && self.refuse_schema.load(std::sync::atomic::Ordering::SeqCst)
        {
            let refused = ControlServerMessage {
                request_id: message.request_id,
                kind: MessageKind::Response as i32,
                payload: Some(control_server_message::Payload::Error(WireError {
                    code: "no_schema".into(),
                    message: "the schema is not ready".into(),
                    ..Default::default()
                })),
            };
            let _ = self
                .events
                .unbounded_send(PeerEvent::ControlChannelMessage(refused.encode_to_vec()));
            return Ok(());
        }
        let fields = self.state_fields.lock().unwrap().clone();
        let answered = match fields {
            Some(fields) => support::answer_schema_with(&self.events, payload, fields),
            None => support::answer_schema(&self.events, payload),
        };
        if answered {
            return Ok(());
        }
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

    fn push_video_frame(&self, track: &str, data: &[u8], _: u32, _: u32) {
        self.encode(ReceivedFrame {
            track: track.into(),
            capture_time_us: None,
            metadata: vec![],
            bgra: data.to_vec(),
        });
    }

    fn push_video_frame_with_metadata(
        &self,
        track: &str,
        data: &[u8],
        _: u32,
        _: u32,
        user_data: &[u8],
    ) {
        self.encode(ReceivedFrame {
            track: track.into(),
            capture_time_us: None,
            metadata: user_data.to_vec(),
            bgra: data.to_vec(),
        });
    }

    fn push_video_frame_with_metadata_at(
        &self,
        track: &str,
        data: &[u8],
        _: u32,
        _: u32,
        user_data: &[u8],
        capture_time_us: i64,
    ) {
        self.encode(ReceivedFrame {
            track: track.into(),
            capture_time_us: Some(capture_time_us),
            metadata: user_data.to_vec(),
            bgra: data.to_vec(),
        });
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

/// A robot on the logging transport, with the transport's events fed to it.
fn robot() -> (Arc<Robot>, Arc<LoggingTransport>) {
    let (tx, mut rx) = mpsc::unbounded();
    let transport = Arc::new(LoggingTransport::new(tx));
    let deps = reactor_core::reactor::ReactorDeps {
        http: Arc::new(LocalRuntime) as SharedHttp,
        auth: Arc::new(StaticAuth(None)) as SharedAuth,
        platform: Arc::new(TokioPlatform) as SharedPlatform,
        peer: transport.clone() as SharedPeer,
    };
    let robot = Arc::new(Robot::new(
        deps,
        RobotConfig::new(API_URL, MODEL).with_local(true),
    ));
    let client = robot.reactor().clone();
    tokio::spawn(async move {
        while let Some(event) = rx.next().await {
            client.handle_peer_event(event).await;
        }
    });
    (robot, transport)
}

async fn connected() -> (Arc<Robot>, Arc<LoggingTransport>) {
    let (robot, transport) = robot();
    tokio::time::timeout(Duration::from_secs(5), robot.connect())
        .await
        .expect("connect() must not hang")
        .unwrap();
    (robot, transport)
}

async fn wait_for(what: &str, done: impl Fn() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(5);
    while !done() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        tokio::time::sleep(Duration::from_millis(2)).await;
    }
}

fn pixels(shade: u8) -> Vec<u8> {
    vec![shade; (W * H * 3) as usize]
}

#[tokio::test(flavor = "multi_thread")]
async fn the_frames_and_the_state_of_one_capture_arrive_with_the_same_stamp() {
    let (robot, transport) = connected().await;

    let mut stamps = Vec::new();
    for shot in 0..3u8 {
        let mut cap = robot.capture();
        let mut buffer = pixels(shot);
        cap.frame("scene", Image::rgb8(W, H, &buffer)).unwrap();
        // The buffer is the caller's again as soon as frame() returns.
        buffer.fill(0xee);
        cap.frame("wrist", Image::rgb8(W, H, &buffer)).unwrap();
        cap.state(json!({"joints": [shot, 0.5]})).unwrap();
        stamps.push(cap.capture_time_us());
        robot.send(cap).unwrap();
        // One capture at a time, so no queue overflows.
        wait_for("the capture's frames", || {
            transport.frames().len() == 2 * (shot as usize + 1)
        })
        .await;
        tokio::time::sleep(Duration::from_millis(1)).await;
    }

    let frames = transport.frames();
    let commands = transport.commands();
    assert_eq!(commands.len(), 3);
    for (shot, stamp) in stamps.iter().enumerate() {
        // Each camera has its own encoder thread, so they may take their
        // frames in either order.
        let mut of_capture: Vec<_> = frames
            .iter()
            .filter(|f| f.capture_time_us == Some(*stamp))
            .collect();
        of_capture.sort_by(|a, b| a.track.cmp(&b.track));
        let tracks: Vec<_> = of_capture.iter().map(|f| f.track.as_str()).collect();
        assert_eq!(tracks, ["scene", "wrist"], "frames of capture {shot}");
        for frame in &of_capture {
            // The stamp is the frame's capture time, never its metadata.
            assert!(frame.metadata.is_empty(), "{frame:?}");
        }
        // RGB in, opaque BGRA to the encoder.
        let shade = shot as u8;
        assert_eq!(
            of_capture[0].bgra,
            [shade, shade, shade, 0xff].repeat((W * H) as usize)
        );
        assert_eq!(
            of_capture[1].bgra,
            [0xee, 0xee, 0xee, 0xff].repeat((W * H) as usize)
        );

        // The state, as observe with the same stamp, fired without a reply.
        let observe = &commands[shot];
        assert_eq!(observe.command, "observe");
        assert_eq!(observe.kind, MessageKind::Notification as i32);
        assert!(observe.request_id.is_empty());
        assert_eq!(
            observe.data,
            json!({"capture_time_us": *stamp as f64, "state": {"joints": [shot as f64, 0.5]}})
        );
    }
    assert!(stamps.windows(2).all(|w| w[0] < w[1]), "{stamps:?}");
    for stats in robot.send_stats() {
        assert_eq!((stats.sent, stats.dropped), (3, 0), "{stats:?}");
    }
    robot.disconnect().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_model_that_declares_its_state_receives_each_field_beside_the_stamp() {
    let (robot, transport) = robot();
    *transport.state_fields.lock().unwrap() =
        Some(json!({"joints": {"type": "array"}, "gripper": {"type": "number"}}));
    robot.connect().await.unwrap();

    let mut cap = robot.capture();
    cap.state(json!({"joints": [0.25, 0.5], "gripper": 1.0}))
        .unwrap();
    let stamp = cap.capture_time_us();
    robot.send(cap).unwrap();
    assert_eq!(
        transport.commands()[0].data,
        json!({"capture_time_us": stamp as f64, "joints": [0.25, 0.5], "gripper": 1.0})
    );
    robot.disconnect().await;

    // The layout is the model's, read again at every connect.
    *transport.state_fields.lock().unwrap() = None;
    robot.connect().await.unwrap();
    let mut cap = robot.capture();
    cap.state(json!({"gripper": 1.0})).unwrap();
    let stamp = cap.capture_time_us();
    robot.send(cap).unwrap();
    assert_eq!(
        transport.commands()[1].data,
        json!({"capture_time_us": stamp as f64, "state": {"gripper": 1.0}})
    );
    robot.disconnect().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn connect_fails_when_the_model_does_not_say_how_it_takes_the_state() {
    let (robot, transport) = robot();
    transport
        .refuse_schema
        .store(true, std::sync::atomic::Ordering::SeqCst);
    let refused = robot.connect().await.unwrap_err().to_string();
    assert!(refused.contains("the schema is not ready"), "{refused}");
    // It is not half connected: nothing can be sent.
    let mut cap = robot.capture();
    cap.state(json!({"gripper": 1.0})).unwrap();
    assert!(matches!(robot.send(cap), Err(SendError::NotConnected)));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_hardware_stamp_reaches_the_encoder_as_the_frames_capture_time() {
    let (robot, transport) = connected().await;
    let mut cap = robot.capture();
    let hardware = cap.capture_time_us() / 2;
    cap.frame_at("wrist", Image::rgb8(W, H, &pixels(1)), hardware)
        .unwrap();
    robot.send(cap).unwrap();
    wait_for("the frame", || transport.frames().len() == 1).await;
    assert_eq!(transport.frames()[0].capture_time_us, Some(hardware));
    // No state, no observe.
    assert!(transport.commands().is_empty());
    robot.disconnect().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_stalled_encoder_never_blocks_send_and_drops_the_oldest_frames() {
    let (robot, transport) = connected().await;
    transport.stall(true);

    let started = Instant::now();
    let sends = 50;
    let mut last = 0;
    for shot in 0..sends {
        let mut cap = robot.capture();
        cap.frame("scene", Image::rgb8(W, H, &pixels(shot as u8)))
            .unwrap();
        cap.state(json!({"shot": shot})).unwrap();
        last = cap.capture_time_us();
        robot.send(cap).unwrap();
    }
    assert!(
        started.elapsed() < Duration::from_secs(1),
        "send() waited on a stalled encoder: {:?}",
        started.elapsed()
    );
    // The state does not wait on the encoder either.
    assert_eq!(transport.commands().len(), sends);

    // At most one frame in the encoder and FRAME_QUEUE_DEPTH queued; every
    // other one was dropped and counted.
    let scene = robot
        .send_stats()
        .into_iter()
        .find(|s| s.camera == "scene")
        .unwrap();
    assert!(
        scene.dropped >= (sends - 1 - FRAME_QUEUE_DEPTH) as u64,
        "{scene:?}"
    );
    assert_eq!(scene.sent, 0);

    transport.stall(false);
    wait_for("the queue to drain", || {
        let scene = robot
            .send_stats()
            .into_iter()
            .find(|s| s.camera == "scene")
            .unwrap();
        scene.sent + scene.dropped == sends as u64
    })
    .await;
    // The newest capture is never the one dropped.
    assert_eq!(
        transport.frames().last().unwrap().capture_time_us,
        Some(last)
    );
    robot.disconnect().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_capture_is_refused_whole_before_connect_or_with_an_unpublished_camera() {
    let (robot, transport) = robot();
    let mut cap = robot.capture();
    cap.state(json!({"joints": []})).unwrap();
    assert!(matches!(robot.send(cap), Err(SendError::NotConnected)));

    tokio::time::timeout(Duration::from_secs(5), robot.connect())
        .await
        .unwrap()
        .unwrap();
    let mut cap = robot.capture();
    cap.frame("scene", Image::rgb8(W, H, &pixels(1))).unwrap();
    cap.frame("elbow", Image::rgb8(W, H, &pixels(1))).unwrap();
    cap.state(json!({"joints": []})).unwrap();
    match robot.send(cap) {
        Err(SendError::UnknownCamera { camera, published }) => {
            assert_eq!(camera, "elbow");
            assert_eq!(published, ["scene", "wrist"]);
        }
        other => panic!("expected UnknownCamera, got {other:?}"),
    }
    // A streamed robot sends a capture per frame, so no past frames: its
    // queues would drop most of them.
    let mut cap = robot.capture();
    let now = cap.capture_time_us();
    cap.frame("scene", Image::rgb8(W, H, &pixels(2))).unwrap();
    cap.frame_at("scene", Image::rgb8(W, H, &pixels(1)), now - 1)
        .unwrap();
    cap.state(json!({"joints": []})).unwrap();
    match robot.send(cap) {
        Err(SendError::PastFrames { camera }) => assert_eq!(camera, "scene"),
        other => panic!("expected PastFrames, got {other:?}"),
    }
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(transport.frames().is_empty());
    assert!(transport.commands().is_empty());

    robot.disconnect().await;
    let mut cap = robot.capture();
    cap.state(json!({"joints": []})).unwrap();
    assert!(matches!(robot.send(cap), Err(SendError::NotConnected)));
    assert!(robot.send_stats().is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_state_the_data_channel_refuses_leaves_none_of_its_frames_queued() {
    let (robot, transport) = connected().await;
    for refuse in [
        |t: &LoggingTransport| t.max_bytes.store(64, std::sync::atomic::Ordering::SeqCst),
        |t: &LoggingTransport| {
            t.max_bytes.store(0, std::sync::atomic::Ordering::SeqCst);
            t.refuse_data
                .store(true, std::sync::atomic::Ordering::SeqCst);
        },
    ] {
        refuse(&transport);
        let mut cap = robot.capture();
        cap.frame("scene", Image::rgb8(W, H, &pixels(1))).unwrap();
        cap.state(json!({"joints": vec![0.0; 64]})).unwrap();
        assert!(matches!(robot.send(cap), Err(SendError::Core(_))));
    }
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(
        transport.frames().is_empty(),
        "no frame of a refused state's capture"
    );
    assert!(robot
        .send_stats()
        .iter()
        .all(|s| s.sent == 0 && s.dropped == 0));
}

#[tokio::test]
async fn a_capture_with_a_state_is_refused_whole_when_joined_lists_no_observe() {
    let (robot, transport) = robot();
    transport
        .no_observe
        .store(true, std::sync::atomic::Ordering::SeqCst);
    tokio::time::timeout(Duration::from_secs(5), robot.connect())
        .await
        .unwrap()
        .unwrap();

    let mut cap = robot.capture();
    cap.frame("scene", Image::rgb8(W, H, &pixels(1))).unwrap();
    cap.state(json!({"joints": []})).unwrap();
    match robot.send(cap) {
        Err(SendError::ObserveNotAllowed { role, allowed }) => {
            assert_eq!(role, "robot");
            assert!(!allowed.iter().any(|c| c == "observe"));
        }
        other => panic!("expected ObserveNotAllowed, got {other:?}"),
    }

    let mut frames_only = robot.capture();
    frames_only
        .frame("scene", Image::rgb8(W, H, &pixels(2)))
        .unwrap();
    robot.send(frames_only).unwrap();
    wait_for("the frame-only capture's frame", || {
        transport.frames().len() == 1
    })
    .await;
    assert!(transport.commands().is_empty());
}

/// A frame an encoder holds as the robot reconnects is handed on, once, on
/// the connection it was pushed on: the new connection does not start until
/// the push is through, and the frame never reaches the new session.
#[tokio::test(flavor = "multi_thread")]
async fn a_frame_on_its_way_as_the_robot_reconnects_never_reaches_the_new_session() {
    let (robot, transport) = connected().await;
    assert_eq!(transport.prepared_count(), 1);
    transport.stall(true);
    let mut old = robot.capture();
    old.frame("scene", Image::rgb8(W, H, &pixels(1))).unwrap();
    let old_stamp = old.capture_time_us();
    robot.send(old).unwrap();
    // The camera's thread took the frame and holds it in the stalled encoder.
    transport.wait_until_encode_entered(old_stamp).await;

    robot.disconnect().await;
    let reconnecting = tokio::spawn({
        let robot = Arc::clone(&robot);
        async move { robot.connect().await }
    });
    // The connect reached connection startup: the status leaves
    // `Disconnected` just before the connect waits for the push in flight.
    wait_for("the connect to start", || {
        robot.reactor().status() != ReactorStatus::Disconnected
    })
    .await;
    assert_eq!(
        transport.prepared_count(),
        1,
        "the new connection started while the old push was in flight"
    );
    assert!(transport.frames().is_empty());

    transport.stall(false);
    tokio::time::timeout(Duration::from_secs(5), reconnecting)
        .await
        .expect("connect() must not hang")
        .unwrap()
        .unwrap();
    assert_eq!(transport.prepared_count(), 2);

    let mut new = robot.capture();
    new.frame("scene", Image::rgb8(W, H, &pixels(2))).unwrap();
    let new_stamp = new.capture_time_us();
    robot.send(new).unwrap();
    wait_for("the new capture's frame", || {
        transport
            .frames()
            .iter()
            .any(|f| f.capture_time_us == Some(new_stamp))
    })
    .await;

    let frames = transport.frames();
    let on = transport.encoded_on.lock().unwrap().clone();
    let with = |stamp: i64| {
        frames
            .iter()
            .zip(&on)
            .filter(move |(f, _)| f.capture_time_us == Some(stamp))
            .map(|(_, connection)| *connection)
            .collect::<Vec<_>>()
    };
    assert_eq!(
        with(old_stamp),
        [1],
        "the old frame, once, on the first connection"
    );
    assert_eq!(with(new_stamp), [2], "the new frame, once, on the second");
    assert_eq!(frames.len(), 2, "no other frame: {frames:?}");
}
