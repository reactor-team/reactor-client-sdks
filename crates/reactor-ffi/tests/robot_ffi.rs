//! The robot's C ABI, called as a host calls it, against a runtime played
//! in-process.
//!
//! [`LocalRuntime`] answers the local HTTP API and the WebRTC signaling, and
//! [`PolicyTransport`] stands in for the peer connection, answering the
//! control channel as the runtime does and sending the model's messages on
//! the data channel. The robot under test is connected through
//! `connect_with_deps`, the core of `reactor_robot_connect` with the
//! transport left to the caller; everything after that goes through the C
//! entry points.

use std::ffi::{CStr, CString};
use std::os::raw::{c_char, c_int, c_void};
use std::ptr;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use futures::channel::mpsc;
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
use reactor_core::protocol::wire::v1::step::StepResult;
use reactor_core::protocol::wire::v1::track::PublishTrackResponse;
use reactor_core::reactor::ReactorDeps;
use reactor_core::runtime::TokioPlatform;
use reactor_core::{SharedAuth, SharedHttp, SharedPeer, SharedPlatform};
use reactor_ffi::robot::{
    connect_with_deps, connect_with_media, MediaReceived, Registration, REACTOR_PENDING_ACTIONS,
    REACTOR_PENDING_DISCONNECTED, REACTOR_PENDING_FAILED, REACTOR_PENDING_OTHER_EPISODE,
    REACTOR_PENDING_SKIPPED, REACTOR_PIXEL_FORMAT_RGB8, REACTOR_ROBOT_CANCELLED,
    REACTOR_ROBOT_CORE_ERROR, REACTOR_ROBOT_INVALID_ARGUMENT, REACTOR_ROBOT_NOT_CONNECTED,
    REACTOR_ROBOT_OK, REACTOR_ROBOT_PENDING, REACTOR_ROBOT_UNKNOWN_CAMERA,
};
use reactor_ffi::{
    reactor_capture_frame, reactor_capture_free, reactor_capture_state_json,
    reactor_capture_time_us, reactor_episode_run_free, reactor_episode_run_wait,
    reactor_free_string, reactor_robot_camera, reactor_robot_capture_begin,
    reactor_robot_clock_now_us, reactor_robot_connect, reactor_robot_connect_cancel,
    reactor_robot_connect_free, reactor_robot_connect_wait, reactor_robot_destroy,
    reactor_robot_end_episode, reactor_robot_episode_record, reactor_robot_episode_run,
    reactor_robot_episode_steps, reactor_robot_execute, reactor_robot_media_received,
    reactor_robot_on_actions, reactor_robot_on_connection, reactor_robot_on_hold,
    reactor_robot_run_stats, reactor_robot_run_wait, reactor_robot_send,
    reactor_robot_send_pending, reactor_robot_session_id, reactor_robot_set,
    reactor_robot_set_begin, reactor_robot_set_cancel, reactor_robot_set_free,
    reactor_robot_set_wait, reactor_robot_start, reactor_robot_start_episode, reactor_robot_state,
    reactor_robot_stop, ReactorEpisodeRun, ReactorPendingOutcome, ReactorRobot,
    ReactorRobotActionRow, ReactorRobotActions, ReactorRobotConnect, ReactorRobotConnectionEvent,
    ReactorRobotFrame, ReactorRobotHold,
};
use reactor_robot::{Mode, ReconnectConfig, RobotConfig};
use serde_json::{json, Value};

const API_URL: &str = "http://localhost:8080";

/// A local runtime's HTTP API and signaling, serving one session of a model
/// with one camera, `scene`. Like a real one, it keeps the session's step
/// results under the `session_id` the client started it with, while
/// transport goes through its own id, `sess_1`.
#[derive(Default)]
struct LocalRuntime {
    results_id: Mutex<Option<String>>,
    /// How many sessions were started, and how many stopped.
    starts: AtomicUsize,
    stops: AtomicUsize,
}

/// What the routes below call the id the robot started its session under.
const RESULTS_ID: &str = "minted";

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
        let results_id = self.results_id.lock().unwrap().clone();
        let path = match &results_id {
            Some(id) => path.replace(
                &format!("/sessions/{id}/steps"),
                &format!("/sessions/{RESULTS_ID}/steps"),
            ),
            None => path.to_owned(),
        };
        if req.method == Method::Post && path == "/stop_session" {
            self.stops.fetch_add(1, Ordering::SeqCst);
        }
        // Like a runtime with stepped generation, it starts the session in
        // the generation asked for, and says so.
        let mut generation = Value::Null;
        if req.method == Method::Post && path == "/start_session" {
            self.starts.fetch_add(1, Ordering::SeqCst);
            let body: Value = serde_json::from_slice(req.body.as_deref().unwrap_or(b"{}")).unwrap();
            *self.results_id.lock().unwrap() = body["session_id"].as_str().map(str::to_owned);
            generation = body["generation"].clone();
        }
        match (req.method, path.as_str()) {
            (Method::Post, "/start_session") => ok(json!({
                "session_id": "sess_1",
                "state": "ACTIVE",
                "generation": generation,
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
            // A reconnect puts a new offer on the connection it had.
            (Method::Post | Method::Put, p)
                if p == format!("{transport}/connections/1/sdp_params") =>
            {
                ok(json!({}))
            }
            (Method::Get, p) if p == format!("{transport}/connections/1/sdp_params") => {
                ok(json!({"sdp_answer": "answer"}))
            }
            (Method::Post, p) if p == format!("{transport}/connections/1/ice_candidates") => {
                ok(json!({}))
            }
            // The step results of one step of episode 1, with its step.json
            // and episode.json.
            (Method::Get, "/sessions/minted/steps") => ok(json!({"steps": [1]})),
            (Method::Get, "/sessions/minted/steps/1") => ok(json!({"step": 1, "files": [
                {"name": "step.json", "content_type": "application/json", "size": 2},
                {"name": "episode.json", "content_type": "application/json", "size": 2},
            ]})),
            (Method::Get, "/sessions/minted/steps/1/step.json") => ok(json!({
                "step": 1, "capture_time_us": 1_000_000, "episode_id": 1, "episode_step": 1,
                "sent": true, "chunk": [[0.5]], "dt_ms": 20.0, "names": ["j0"], "extra": {},
                "generate_ms": 4.0, "observation_age_ms": 6.0, "capture_to_action_ms": null,
                "task": "pick", "skew_us": {"scene": 0}, "repeated": [], "missing": [],
            })),
            (Method::Get, "/sessions/minted/steps/1/episode.json") => ok(json!({
                "episode_id": 1, "task": "pick", "seed": null, "metadata": {}, "steps": 1,
                "duration_ms": 30.0, "result": "success", "reason": null,
                "detail": null,
            })),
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
    /// Model messages the robot sent on the data channel.
    sent: Mutex<Vec<Value>>,
    /// Each camera frame handed to its encoder, with its capture stamp.
    frames: Mutex<Vec<(String, i64)>>,
    /// Episodes started in the session, and whether the newest still runs.
    episodes: Mutex<(u64, bool)>,
    /// Whether to hold the answer to the next `set_*`, and the request id of
    /// the one held.
    hold_set: AtomicBool,
    held_set: Mutex<Option<String>>,
    /// The `join`s the robot sent, one per connection.
    joins: AtomicUsize,
    /// The commands of each step request the robot sent, in order.
    steps: Mutex<Vec<Vec<Value>>>,
}

impl PolicyTransport {
    /// Answers the request `request_id` with no body.
    fn acknowledge(&self, request_id: &str) {
        let encoded = DataServerMessage {
            request_id: request_id.into(),
            kind: MessageKind::Response as i32,
            payload: None,
        }
        .encode_to_vec();
        let _ = self
            .events
            .unbounded_send(PeerEvent::DataChannelMessage(encoded));
    }

    /// Answers the request `request_id` with `message`.
    fn answer(&self, request_id: &str, message: &Value) {
        let encoded = DataServerMessage {
            request_id: request_id.into(),
            kind: MessageKind::Response as i32,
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

    /// Runs an episode command as a robot policy does: it announces the
    /// boundary to every client, then replies, a start with the episode it
    /// started.
    fn episode_command(&self, request_id: &str, command: &str, data: &Value) {
        let mut episodes = self.episodes.lock().unwrap();
        if command == "start_episode" {
            episodes.0 += 1;
            episodes.1 = true;
            let started = json!({"type": "episode_started", "data": {
                "episode_id": episodes.0,
                "task": data.get("task").cloned().unwrap_or(Value::Null),
                "seed": data.get("seed").cloned().unwrap_or(Value::Null),
                "metadata": data.get("metadata").cloned().unwrap_or(json!({})),
            }});
            self.broadcast(started.clone());
            self.answer(request_id, &started);
            return;
        } else {
            episodes.1 = false;
            let aborted = data.get("result").and_then(Value::as_str) == Some("aborted");
            self.broadcast(json!({"type": "episode_ended", "data": {
                "episode_id": episodes.0,
                "result": if aborted { "aborted" } else { "success" },
                "steps": 1, "duration_ms": 10.0,
            }}));
        }
        self.acknowledge(request_id);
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
        // Once the robot is destroyed nobody reads this end any more.
        let _ = self
            .events
            .unbounded_send(PeerEvent::DataChannelMessage(encoded));
    }

    /// Runs the step request `request_id` as a stepped robot policy does:
    /// its result carries, as `data`, the actions of the capture its
    /// `observe` call names.
    fn step(&self, request_id: &str, commands: Vec<Value>) {
        let step = {
            let mut steps = self.steps.lock().unwrap();
            steps.push(commands.clone());
            steps.len() as u64
        };
        let stamp = commands
            .iter()
            .find(|c| c["type"] == "observe")
            .map(|c| c["data"]["capture_time_us"].clone())
            .unwrap_or(Value::Null);
        let mut data = actions(step - 1)["data"].clone();
        data["capture_time_us"] = stamp;
        let encoded = DataServerMessage {
            request_id: request_id.into(),
            kind: MessageKind::Response as i32,
            payload: Some(data_server_message::Payload::StepResult(StepResult {
                step,
                data: Some(serde_json::to_vec(&data).unwrap()),
                ..Default::default()
            })),
        }
        .encode_to_vec();
        let _ = self
            .events
            .unbounded_send(PeerEvent::DataChannelMessage(encoded));
    }

    /// Answers the `join` request `request_id` as a robot policy does.
    fn joined(&self, request_id: &str, role: &Value) {
        let encoded = DataServerMessage {
            request_id: request_id.into(),
            kind: MessageKind::Response as i32,
            payload: Some(data_server_message::Payload::Message(ModelMessage {
                r#type: "joined".into(),
                data: value_to_struct(json!({
                    "role": role,
                    "step": true,
                    "commands": ["join", "observe", "start_episode", "end_episode", "set_task"],
                })),
            })),
        }
        .encode_to_vec();
        let _ = self
            .events
            .unbounded_send(PeerEvent::DataChannelMessage(encoded));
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
        if let Ok(message) = DataClientMessage::decode(payload) {
            if let Some(data_client_message::Payload::RequestStep(request)) = &message.payload {
                let commands = request
                    .commands
                    .iter()
                    .map(|c| {
                        let data = c.data.clone().map(struct_to_value).unwrap_or(Value::Null);
                        json!({"type": c.r#type, "data": data})
                    })
                    .collect();
                self.step(&message.request_id, commands);
                return Ok(());
            }
            if let Some(data_client_message::Payload::Command(command)) = message.payload {
                let data = command.data.map(struct_to_value).unwrap_or(Value::Null);
                if command.r#type == "join" {
                    self.joins.fetch_add(1, Ordering::SeqCst);
                    self.joined(&message.request_id, &data["role"]);
                    return Ok(());
                }
                self.sent
                    .lock()
                    .unwrap()
                    .push(json!({"type": command.r#type, "data": data}));
                if matches!(command.r#type.as_str(), "start_episode" | "end_episode") {
                    self.episode_command(&message.request_id, &command.r#type, &data);
                } else if command.r#type.starts_with("set_") {
                    if self.hold_set.swap(false, Ordering::SeqCst) {
                        *self.held_set.lock().unwrap() = Some(message.request_id);
                    } else {
                        self.acknowledge(&message.request_id);
                    }
                }
            }
        }
        Ok(())
    }

    fn send_control(&self, payload: &[u8]) -> Result<(), CoreError> {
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

    fn push_video_frame_with_metadata_at(
        &self,
        track_name: &str,
        _: &[u8],
        _: u32,
        _: u32,
        _: &[u8],
        capture_time_us: i64,
    ) {
        self.frames
            .lock()
            .unwrap()
            .push((track_name.to_owned(), capture_time_us));
    }

    /// Messages travel whole in-process, so a stepped session may run on it.
    fn data_channel_chunked(&self) -> bool {
        true
    }
}

/// Connects a robot of `config` to the in-process runtime.
fn connect(
    config: RobotConfig,
) -> (
    Result<*mut ReactorRobot, (c_int, String)>,
    Arc<PolicyTransport>,
) {
    let (tx, rx) = mpsc::unbounded();
    let transport = Arc::new(PolicyTransport {
        events: tx,
        sent: Mutex::default(),
        frames: Mutex::default(),
        episodes: Mutex::default(),
        hold_set: AtomicBool::new(false),
        held_set: Mutex::default(),
        joins: AtomicUsize::new(0),
        steps: Mutex::default(),
    });
    let deps = ReactorDeps {
        http: Arc::new(LocalRuntime::default()) as SharedHttp,
        auth: Arc::new(StaticAuth(None)) as SharedAuth,
        platform: Arc::new(TokioPlatform::new()) as SharedPlatform,
        peer: transport.clone() as SharedPeer,
    };
    let robot = connect_with_deps(config, deps, rx).map(Box::into_raw);
    (robot, transport)
}

/// Starts connecting a robot of `config` to the in-process runtime, or to
/// `http` instead when given, without waiting.
fn start_connect(
    config: RobotConfig,
    http: Option<SharedHttp>,
) -> (*mut ReactorRobotConnect, Arc<PolicyTransport>) {
    start_registered(config, &Registration::default(), http)
}

/// [`start_connect`] for a robot that registered `registration`.
fn start_registered(
    config: RobotConfig,
    registration: &Registration,
    http: Option<SharedHttp>,
) -> (*mut ReactorRobotConnect, Arc<PolicyTransport>) {
    let (tx, rx) = mpsc::unbounded();
    let transport = Arc::new(PolicyTransport {
        events: tx,
        sent: Mutex::default(),
        frames: Mutex::default(),
        episodes: Mutex::default(),
        hold_set: AtomicBool::new(false),
        held_set: Mutex::default(),
        joins: AtomicUsize::new(0),
        steps: Mutex::default(),
    });
    let deps = ReactorDeps {
        http: http.unwrap_or_else(|| Arc::new(LocalRuntime::default()) as SharedHttp),
        auth: Arc::new(StaticAuth(None)) as SharedAuth,
        platform: Arc::new(TokioPlatform::new()) as SharedPlatform,
        peer: transport.clone() as SharedPeer,
    };
    let connect =
        ReactorRobotConnect::start_registered(config, registration, deps, rx, Arc::default());
    (Box::into_raw(connect), transport)
}

/// A runtime nobody reaches: every request fails as a refused connection
/// does, which connect tries again after.
struct Unreachable(AtomicUsize);

#[reactor_core::async_trait]
impl HttpClient for Unreachable {
    async fn request(&self, _: HttpRequest) -> Result<HttpResponse, CoreError> {
        self.0.fetch_add(1, Ordering::SeqCst);
        Err(CoreError::Http("connection refused".into()))
    }
}

fn connected() -> (*mut ReactorRobot, Arc<PolicyTransport>) {
    let (robot, transport) = connect(RobotConfig::new(API_URL, "robot-echo").with_local(true));
    (robot.expect("the robot connects"), transport)
}

fn actions(step: u64) -> Value {
    json!({"type": "actions", "data": {
        "step": step,
        "capture_time_us": 1_000_000 + step * 33_000,
        "chunk": [[step as f64, 0.5], [step as f64 + 0.25, 0.75]],
        "dt_ms": 20.0,
        "names": ["j0", "j1"],
        "extra": {"gripper": "open"},
        "generate_ms": 4.0,
        "observation_age_ms": 6.0,
    }})
}

fn wait_for(what: &str, done: impl Fn() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(5);
    while !done() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        thread::sleep(Duration::from_millis(2));
    }
}

/// Takes the message a call stored in `error_out`, releasing it.
unsafe fn take_message(error: *mut c_char) -> String {
    assert!(!error.is_null(), "a failed call stores a message");
    let message = CStr::from_ptr(error).to_str().unwrap().to_owned();
    reactor_free_string(error);
    message
}

/// What the C callback copied out of each call.
#[derive(Default)]
struct Seen {
    actions: Mutex<Vec<Value>>,
    /// Set while a call is inside the callback.
    inside: AtomicBool,
    /// Set by the test to let a blocked call return.
    release: AtomicBool,
    /// Whether calls block until `release`.
    block: AtomicBool,
    calls: AtomicUsize,
}

unsafe extern "C" fn record(actions: *const ReactorRobotActions, user_data: *mut c_void) {
    let seen = &*(user_data as *const Seen);
    let a = &*actions;
    let chunk = std::slice::from_raw_parts(a.chunk, a.rows * a.columns).to_vec();
    let names: Option<Vec<String>> = (!a.names.is_null()).then(|| {
        std::slice::from_raw_parts(a.names, a.columns)
            .iter()
            .map(|n| CStr::from_ptr(*n).to_str().unwrap().to_owned())
            .collect()
    });
    let extra: Value =
        serde_json::from_str(CStr::from_ptr(a.extra_json).to_str().unwrap()).unwrap();
    seen.actions.lock().unwrap().push(json!({
        "step": a.step,
        "capture_time_us": a.capture_time_us,
        "rows": a.rows,
        "columns": a.columns,
        "chunk": chunk,
        "dt_ms": a.dt_ms,
        "names": names,
        "extra": extra,
        "generate_ms": a.generate_ms,
        "observation_age_ms": a.observation_age_ms,
        "episode_id": a.episode_id,
    }));
    seen.inside.store(true, Ordering::SeqCst);
    while seen.block.load(Ordering::SeqCst) && !seen.release.load(Ordering::SeqCst) {
        thread::sleep(Duration::from_millis(1));
    }
    seen.calls.fetch_add(1, Ordering::SeqCst);
    seen.inside.store(false, Ordering::SeqCst);
}

#[test]
fn the_actions_reach_the_c_callback_with_every_field_and_the_user_data() {
    let (robot, transport) = connected();
    let seen = Box::new(Seen::default());
    let user_data = &*seen as *const Seen as *mut c_void;
    unsafe {
        assert_eq!(
            reactor_robot_on_actions(robot, Some(record), user_data),
            REACTOR_ROBOT_OK
        );
    }
    transport.broadcast(actions(0));
    transport.broadcast(actions(1));
    wait_for("two actions", || seen.calls.load(Ordering::SeqCst) == 2);

    let got = seen.actions.lock().unwrap().clone();
    assert_eq!(got[0]["step"], 0);
    assert_eq!(got[1]["step"], 1);
    assert_eq!(got[1]["capture_time_us"], 1_033_000);
    assert_eq!(
        (got[1]["rows"].clone(), got[1]["columns"].clone()),
        (json!(2), json!(2))
    );
    assert_eq!(got[1]["chunk"], json!([1.0, 0.5, 1.25, 0.75]));
    assert_eq!(got[1]["dt_ms"], 20.0);
    assert_eq!(got[1]["names"], json!(["j0", "j1"]));
    assert_eq!(got[1]["extra"], json!({"gripper": "open"}));
    assert_eq!(got[1]["generate_ms"], 4.0);
    assert_eq!(got[1]["observation_age_ms"], 6.0);
    // A model without episodes names none: 0.
    assert_eq!(got[1]["episode_id"], 0);

    // Unnamed columns arrive as a null pointer.
    let mut unnamed = actions(2);
    unnamed["data"]["names"] = Value::Null;
    transport.broadcast(unnamed);
    wait_for("the unnamed actions", || {
        seen.calls.load(Ordering::SeqCst) == 3
    });
    assert_eq!(seen.actions.lock().unwrap()[2]["names"], Value::Null);

    unsafe { assert_eq!(reactor_robot_destroy(robot), 0) };
}

#[test]
fn episodes_start_and_end_through_the_c_abi_and_a_chunk_of_another_is_dropped() {
    let (robot, transport) = connected();
    let seen = Box::new(Seen::default());
    let user_data = &*seen as *const Seen as *mut c_void;
    let start =
        CString::new(r#"{"task": "pick the cube", "seed": 7, "metadata": {"k": 1}}"#).unwrap();
    unsafe {
        assert_eq!(
            reactor_robot_on_actions(robot, Some(record), user_data),
            REACTOR_ROBOT_OK
        );
        let mut episode = 0_u64;
        let mut error: *mut c_char = ptr::null_mut();
        assert_eq!(
            reactor_robot_start_episode(robot, start.as_ptr(), &mut episode, &mut error),
            REACTOR_ROBOT_OK
        );
        assert_eq!(episode, 1);
        assert!(error.is_null());

        let with_episode = |step: u64, id: u64| {
            let mut message = actions(step);
            message["data"]["episode_id"] = json!(id);
            transport.broadcast(message);
        };
        with_episode(0, 1);
        wait_for("the episode's step", || {
            seen.calls.load(Ordering::SeqCst) == 1
        });

        let mut ended = -1;
        assert_eq!(
            reactor_robot_end_episode(robot, 1, 1, &mut ended, &mut error),
            REACTOR_ROBOT_OK
        );
        assert_eq!(ended, 1);
        // Ending it again sends nothing: it no longer runs.
        assert_eq!(
            reactor_robot_end_episode(robot, 1, 0, &mut ended, &mut error),
            REACTOR_ROBOT_OK
        );
        assert_eq!(ended, 0);

        // Null asks nothing of the episode.
        assert_eq!(
            reactor_robot_start_episode(robot, ptr::null(), &mut episode, &mut error),
            REACTOR_ROBOT_OK
        );
        assert_eq!(episode, 2);
        with_episode(1, 1);
        with_episode(2, 2);
        wait_for("the second episode's step", || {
            seen.calls.load(Ordering::SeqCst) == 2
        });
        let got = seen.actions.lock().unwrap().clone();
        assert_eq!(
            got.iter()
                .map(|a| (a["step"].clone(), a["episode_id"].clone()))
                .collect::<Vec<_>>(),
            [(json!(0), json!(1)), (json!(2), json!(2))]
        );

        let sent: Vec<Value> = transport.sent.lock().unwrap().clone();
        assert_eq!(
            sent,
            [
                json!({"type": "start_episode", "data":
                    {"task": "pick the cube", "seed": 7.0, "metadata": {"k": 1.0}}}),
                json!({"type": "end_episode", "data": {"result": "aborted", "episode_id": 1.0}}),
                json!({"type": "start_episode", "data": {}}),
            ]
        );

        // An unknown key, or a field of the wrong type, is refused before
        // anything is sent.
        for bad in [r#"{"task": "x", "speed": 2}"#, r#"{"seed": "7"}"#, "[]"] {
            let bad = CString::new(bad).unwrap();
            episode = 99;
            assert_eq!(
                reactor_robot_start_episode(robot, bad.as_ptr(), &mut episode, &mut error),
                REACTOR_ROBOT_INVALID_ARGUMENT
            );
            assert!(!take_message(error).is_empty());
            error = ptr::null_mut();
            assert_eq!(episode, 99);
        }
        assert_eq!(transport.sent.lock().unwrap().len(), 3);
        assert_eq!(
            reactor_robot_start_episode(
                ptr::null_mut(),
                ptr::null(),
                &mut episode,
                ptr::null_mut()
            ),
            REACTOR_ROBOT_INVALID_ARGUMENT
        );
        assert_eq!(
            reactor_robot_end_episode(robot, 2, 0, ptr::null_mut(), ptr::null_mut()),
            REACTOR_ROBOT_INVALID_ARGUMENT
        );
        assert_eq!(reactor_robot_destroy(robot), 0);
    }
}

/// Waits on `run` on a thread of its own, as a host does while it keeps
/// sending, and returns the status and the result or error message.
fn wait_on(run: *mut ReactorEpisodeRun) -> thread::JoinHandle<(c_int, String)> {
    let run = run as usize;
    thread::spawn(move || unsafe {
        let run = run as *mut ReactorEpisodeRun;
        let (mut result, mut error): (*mut c_char, *mut c_char) =
            (ptr::null_mut(), ptr::null_mut());
        let status = reactor_episode_run_wait(run, &mut result, &mut error);
        reactor_episode_run_free(run);
        let text = if status == REACTOR_ROBOT_OK {
            take_message(result)
        } else {
            take_message(error)
        };
        (status, text)
    })
}

#[test]
fn an_episode_runs_through_the_c_abi_until_its_max_steps() {
    let (robot, transport) = connected();
    let seen = Box::new(Seen::default());
    let user_data = &*seen as *const Seen as *mut c_void;
    unsafe {
        assert_eq!(
            reactor_robot_on_actions(robot, Some(record), user_data),
            REACTOR_ROBOT_OK
        );
        let mut episode = 0_u64;
        let mut error: *mut c_char = ptr::null_mut();
        assert_eq!(
            reactor_robot_start_episode(robot, ptr::null(), &mut episode, &mut error),
            REACTOR_ROBOT_OK
        );
        let waiting = wait_on(reactor_robot_episode_run(robot, episode, 2));
        for step in 0..2 {
            let mut message = actions(step);
            message["data"]["episode_id"] = json!(episode);
            transport.broadcast(message);
        }
        let (status, result) = waiting.join().unwrap();
        assert_eq!(status, REACTOR_ROBOT_OK, "{result}");
        let result: Value = serde_json::from_str(&result).unwrap();
        assert_eq!(result["episode_id"], json!(episode));
        assert_eq!(result["result"], json!("success"));
        assert_eq!(result["reached_max_steps"], json!(true));
        assert!(result["steps"].is_u64() && result["duration_ms"].is_f64());
        assert_eq!(seen.calls.load(Ordering::SeqCst), 2);
        assert_eq!(
            transport.sent.lock().unwrap().last().unwrap(),
            &json!({"type": "end_episode", "data": {"episode_id": episode as f64}})
        );

        // An episode that is not the newest to run or end is refused.
        let waiting = wait_on(reactor_robot_episode_run(robot, 9, -1));
        assert_eq!(waiting.join().unwrap().0, REACTOR_ROBOT_INVALID_ARGUMENT);

        assert!(reactor_robot_episode_run(ptr::null_mut(), 1, -1).is_null());
        let mut result: *mut c_char = ptr::null_mut();
        assert_eq!(
            reactor_episode_run_wait(ptr::null_mut(), &mut result, ptr::null_mut()),
            REACTOR_ROBOT_INVALID_ARGUMENT
        );
        reactor_episode_run_free(ptr::null_mut());
        assert_eq!(reactor_robot_destroy(robot), 0);
    }
}

#[test]
fn destroy_ends_the_wait_on_a_running_episode() {
    let (robot, _transport) = connected();
    unsafe {
        let mut episode = 0_u64;
        let mut error: *mut c_char = ptr::null_mut();
        assert_eq!(
            reactor_robot_start_episode(robot, ptr::null(), &mut episode, &mut error),
            REACTOR_ROBOT_OK
        );
        let waiting = wait_on(reactor_robot_episode_run(robot, episode, -1));
        thread::sleep(Duration::from_millis(20));
        assert!(!waiting.is_finished());
        assert_eq!(reactor_robot_destroy(robot), 0);
        let (status, message) = waiting.join().unwrap();
        assert_eq!(status, REACTOR_ROBOT_NOT_CONNECTED, "{message}");
    }
}

#[test]
fn destroy_waits_for_the_callback_in_flight_and_none_runs_after() {
    let (robot, transport) = connected();
    let seen = Arc::new(Seen::default());
    seen.block.store(true, Ordering::SeqCst);
    unsafe {
        reactor_robot_on_actions(robot, Some(record), Arc::as_ptr(&seen) as *mut c_void);
    }
    transport.broadcast(actions(0));
    wait_for("the callback to be entered", || {
        seen.inside.load(Ordering::SeqCst)
    });

    let robot_addr = robot as usize;
    let returned = Arc::new(AtomicBool::new(false));
    let flag = returned.clone();
    let destroyer = thread::spawn(move || {
        let status = unsafe { reactor_robot_destroy(robot_addr as *mut ReactorRobot) };
        flag.store(true, Ordering::SeqCst);
        status
    });
    // More actions while destroy is waiting: none of them may start a call.
    transport.broadcast(actions(1));
    thread::sleep(Duration::from_millis(200));
    assert!(
        !returned.load(Ordering::SeqCst),
        "destroy returned while a callback was still running"
    );

    seen.release.store(true, Ordering::SeqCst);
    assert_eq!(destroyer.join().unwrap(), 0);
    assert!(!seen.inside.load(Ordering::SeqCst));
    let calls = seen.calls.load(Ordering::SeqCst);
    assert_eq!(calls, 1);

    // After a 0, nothing calls back, whatever the transport still delivers.
    transport.broadcast(actions(2));
    thread::sleep(Duration::from_millis(100));
    assert_eq!(seen.calls.load(Ordering::SeqCst), calls);
}

/// The robot a callback destroys from inside itself, and what destroy said.
struct Reentrant {
    robot: AtomicUsize,
    status: Mutex<Option<c_int>>,
}

unsafe extern "C" fn destroy_from_inside(_: *const ReactorRobotActions, user_data: *mut c_void) {
    let reentrant = &*(user_data as *const Reentrant);
    let robot = reentrant.robot.swap(0, Ordering::SeqCst);
    if robot != 0 {
        let status = reactor_robot_destroy(robot as *mut ReactorRobot);
        *reentrant.status.lock().unwrap() = Some(status);
    }
}

#[test]
fn destroy_from_inside_the_callback_returns_minus_one_without_waiting_on_itself() {
    let (robot, transport) = connected();
    let reentrant = Arc::new(Reentrant {
        robot: AtomicUsize::new(robot as usize),
        status: Mutex::default(),
    });
    unsafe {
        reactor_robot_on_actions(
            robot,
            Some(destroy_from_inside),
            Arc::as_ptr(&reentrant) as *mut c_void,
        );
    }
    transport.broadcast(actions(0));
    wait_for("destroy to return", || {
        reentrant.status.lock().unwrap().is_some()
    });
    assert_eq!(*reentrant.status.lock().unwrap(), Some(-1));
}

#[test]
fn a_capture_sends_its_state_under_its_stamp() {
    let (robot, transport) = connected();
    unsafe {
        let before = reactor_robot_clock_now_us();
        let capture = reactor_robot_capture_begin(robot);
        assert!(!capture.is_null());
        let stamp = reactor_capture_time_us(capture);
        assert!(before <= stamp && stamp <= reactor_robot_clock_now_us());

        let scene = CString::new("scene").unwrap();
        let mut pixels = [7u8; 4 * 2 * 3];
        let mut error = ptr::null_mut();
        let status = reactor_capture_frame(
            capture,
            scene.as_ptr(),
            REACTOR_PIXEL_FORMAT_RGB8,
            4,
            2,
            pixels.as_ptr(),
            pixels.len(),
            ptr::null(),
            &mut error,
        );
        assert_eq!(status, REACTOR_ROBOT_OK);
        assert!(error.is_null());
        // The capture copied the frame; the buffer is the caller's again.
        pixels.fill(0);

        let state = CString::new(r#"{"joints": [0.1, 0.2]}"#).unwrap();
        assert_eq!(
            reactor_capture_state_json(capture, state.as_ptr(), &mut error),
            REACTOR_ROBOT_OK
        );
        assert_eq!(
            reactor_robot_send(robot, capture, &mut error),
            REACTOR_ROBOT_OK
        );

        wait_for("the observe message", || {
            transport
                .sent
                .lock()
                .unwrap()
                .iter()
                .any(|m| m["type"] == "observe")
        });
        let observe = transport
            .sent
            .lock()
            .unwrap()
            .iter()
            .find(|m| m["type"] == "observe")
            .cloned()
            .unwrap();
        assert_eq!(
            observe["data"]["capture_time_us"].as_f64(),
            Some(stamp as f64)
        );
        assert_eq!(observe["data"]["state"], json!({"joints": [0.1, 0.2]}));

        // A frame with no stamp of its own carries the capture's; one stamped
        // in hardware carries that stamp, to the encoder.
        let second = reactor_robot_capture_begin(robot);
        let hardware: i64 = reactor_capture_time_us(second) + 1_500;
        let status = reactor_capture_frame(
            second,
            scene.as_ptr(),
            REACTOR_PIXEL_FORMAT_RGB8,
            4,
            2,
            pixels.as_ptr(),
            pixels.len(),
            &hardware,
            &mut error,
        );
        assert_eq!(status, REACTOR_ROBOT_OK);
        assert_eq!(
            reactor_robot_send(robot, second, &mut error),
            REACTOR_ROBOT_OK
        );
        wait_for("both frames at the encoder", || {
            transport.frames.lock().unwrap().len() == 2
        });
        assert_eq!(
            *transport.frames.lock().unwrap(),
            [
                ("scene".to_string(), stamp),
                ("scene".to_string(), hardware)
            ]
        );

        assert_eq!(reactor_robot_destroy(robot), 0);
    }
}

#[test]
fn a_stepped_robot_sends_each_capture_as_a_step_and_its_result_reaches_the_c_callback() {
    let (robot, transport) = connect(
        RobotConfig::new(API_URL, "robot-echo")
            .with_local(true)
            .with_mode(Mode::Stepped),
    );
    let robot = robot.expect("the stepped robot connects");
    let seen = Box::new(Seen::default());
    let user_data = &*seen as *const Seen as *mut c_void;
    let scene = CString::new("scene").unwrap();
    let pixels = [7u8; 4 * 2 * 3];
    let mut stamps = Vec::new();
    unsafe {
        assert_eq!(
            reactor_robot_on_actions(robot, Some(record), user_data),
            REACTOR_ROBOT_OK
        );
        for joints in [0.1, 0.2] {
            let capture = reactor_robot_capture_begin(robot);
            assert!(!capture.is_null());
            stamps.push(reactor_capture_time_us(capture));
            let mut error = ptr::null_mut();
            assert_eq!(
                reactor_capture_frame(
                    capture,
                    scene.as_ptr(),
                    REACTOR_PIXEL_FORMAT_RGB8,
                    4,
                    2,
                    pixels.as_ptr(),
                    pixels.len(),
                    ptr::null(),
                    &mut error,
                ),
                REACTOR_ROBOT_OK
            );
            let state = CString::new(json!({ "joints": [joints] }).to_string()).unwrap();
            assert_eq!(
                reactor_capture_state_json(capture, state.as_ptr(), &mut error),
                REACTOR_ROBOT_OK
            );
            assert_eq!(
                reactor_robot_send(robot, capture, &mut error),
                REACTOR_ROBOT_OK
            );
            let sent = stamps.len();
            // One step at a time: the next capture goes once this one's
            // result came back.
            wait_for("the step's actions", || {
                seen.calls.load(Ordering::SeqCst) == sent
            });
        }
    }

    // Each capture was one step request, its state in the step's observe
    // call under its stamp, and never an observe message of its own.
    let steps = transport.steps.lock().unwrap().clone();
    assert_eq!(steps.len(), 2);
    for (commands, (stamp, joints)) in steps.iter().zip(stamps.iter().zip([0.1, 0.2])) {
        assert_eq!(
            commands,
            &vec![json!({"type": "observe", "data": {
                "capture_time_us": *stamp as f64,
                "state": {"joints": [joints]},
            }})]
        );
    }
    assert!(!transport
        .sent
        .lock()
        .unwrap()
        .iter()
        .any(|m| m["type"] == "observe"));
    let got = seen.actions.lock().unwrap().clone();
    let got_stamps: Vec<_> = got.iter().map(|a| a["capture_time_us"].clone()).collect();
    assert_eq!(got_stamps, vec![json!(stamps[0]), json!(stamps[1])]);
    assert_eq!(got[1]["step"], 1);
    assert_eq!(got[1]["chunk"], json!([1.0, 0.5, 1.25, 0.75]));

    unsafe { assert_eq!(reactor_robot_destroy(robot), 0) };
}

#[test]
fn an_episodes_step_results_are_read_and_recorded_through_the_c_abi() {
    let (robot, _transport) = connected();
    let dir = std::env::temp_dir().join(format!("reactor-ffi-record-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    unsafe {
        let mut json: *mut c_char = ptr::null_mut();
        let mut error: *mut c_char = ptr::null_mut();
        assert_eq!(
            reactor_robot_episode_steps(robot, 1, &mut json, &mut error),
            REACTOR_ROBOT_OK
        );
        let steps: Value = serde_json::from_str(CStr::from_ptr(json).to_str().unwrap()).unwrap();
        reactor_free_string(json);
        assert_eq!(steps.as_array().unwrap().len(), 1);
        assert_eq!(steps[0]["chunk"], json!([[0.5]]));
        assert_eq!(steps[0]["files"][0]["name"], "step.json");

        let path = CString::new(dir.to_str().unwrap()).unwrap();
        json = ptr::null_mut();
        assert_eq!(
            reactor_robot_episode_record(robot, 1, path.as_ptr(), &mut json, &mut error),
            REACTOR_ROBOT_OK
        );
        let recording: Value =
            serde_json::from_str(CStr::from_ptr(json).to_str().unwrap()).unwrap();
        reactor_free_string(json);
        // The id the robot minted for its local session, not the transport's.
        let session_id = recording["session_id"].as_str().unwrap();
        assert_ne!(session_id, "sess_1");
        assert_eq!(session_id.len(), 36, "{session_id}");
        assert_eq!(recording["cameras"], json!(["scene"]));
        assert_eq!(recording["steps"], json!([1]));
        assert_eq!(recording["episode"]["result"], "success");
        assert!(dir.join("steps/00000001/step.json").is_file());

        // Into a directory that holds anything, nothing is written.
        assert_eq!(
            reactor_robot_episode_record(robot, 1, path.as_ptr(), &mut json, &mut error),
            REACTOR_ROBOT_INVALID_ARGUMENT
        );
        assert!(take_message(error).contains("not empty"));
        // An episode with no step left.
        error = ptr::null_mut();
        json = ptr::null_mut();
        assert_eq!(
            reactor_robot_episode_steps(robot, 2, &mut json, &mut error),
            REACTOR_ROBOT_OK
        );
        assert_eq!(CStr::from_ptr(json).to_str().unwrap(), "[]");
        reactor_free_string(json);
        assert_eq!(
            reactor_robot_episode_steps(ptr::null_mut(), 1, &mut json, ptr::null_mut()),
            REACTOR_ROBOT_INVALID_ARGUMENT
        );
        assert_eq!(
            reactor_robot_episode_record(robot, 1, ptr::null(), &mut json, ptr::null_mut()),
            REACTOR_ROBOT_INVALID_ARGUMENT
        );
        reactor_robot_destroy(robot);
    }
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn refused_arguments_return_a_status_and_a_message() {
    let (robot, _transport) = connected();
    unsafe {
        let scene = CString::new("scene").unwrap();
        let pixels = [0u8; 4 * 2 * 3];
        let capture = reactor_robot_capture_begin(robot);
        let mut error = ptr::null_mut();

        // A buffer of the wrong size.
        let status = reactor_capture_frame(
            capture,
            scene.as_ptr(),
            REACTOR_PIXEL_FORMAT_RGB8,
            4,
            3,
            pixels.as_ptr(),
            pixels.len(),
            ptr::null(),
            &mut error,
        );
        assert_eq!(status, REACTOR_ROBOT_INVALID_ARGUMENT);
        assert!(take_message(error).contains("24 bytes"));

        // An unknown pixel format.
        error = ptr::null_mut();
        let status = reactor_capture_frame(
            capture,
            scene.as_ptr(),
            99,
            4,
            2,
            pixels.as_ptr(),
            pixels.len(),
            ptr::null(),
            &mut error,
        );
        assert_eq!(status, REACTOR_ROBOT_INVALID_ARGUMENT);
        assert!(take_message(error).contains("pixel format"));

        // A negative hardware stamp.
        error = ptr::null_mut();
        let negative = -5i64;
        let status = reactor_capture_frame(
            capture,
            scene.as_ptr(),
            REACTOR_PIXEL_FORMAT_RGB8,
            4,
            2,
            pixels.as_ptr(),
            pixels.len(),
            &negative,
            &mut error,
        );
        assert_eq!(status, REACTOR_ROBOT_INVALID_ARGUMENT);
        assert!(take_message(error).contains("negative"));

        // A state that is not JSON, and one that is not an object.
        for (raw, expected) in [("{nope", "not JSON"), ("[1, 2]", "array")] {
            error = ptr::null_mut();
            let state = CString::new(raw).unwrap();
            let status = reactor_capture_state_json(capture, state.as_ptr(), &mut error);
            assert_eq!(status, REACTOR_ROBOT_INVALID_ARGUMENT);
            assert!(take_message(error).contains(expected), "{raw}");
        }

        // Null pointers. A null error_out only loses the message.
        error = ptr::null_mut();
        let status = reactor_capture_state_json(ptr::null_mut(), scene.as_ptr(), &mut error);
        assert_eq!(status, REACTOR_ROBOT_INVALID_ARGUMENT);
        assert!(take_message(error).contains("capture is null"));
        assert_eq!(
            reactor_capture_state_json(capture, ptr::null(), ptr::null_mut()),
            REACTOR_ROBOT_INVALID_ARGUMENT
        );
        error = ptr::null_mut();
        assert_eq!(
            reactor_robot_send(robot, ptr::null_mut(), &mut error),
            REACTOR_ROBOT_INVALID_ARGUMENT
        );
        assert!(take_message(error).contains("capture is null"));
        assert_eq!(
            reactor_robot_on_actions(ptr::null_mut(), None, ptr::null_mut()),
            REACTOR_ROBOT_INVALID_ARGUMENT
        );
        assert!(reactor_robot_capture_begin(ptr::null_mut()).is_null());
        assert_eq!(reactor_capture_time_us(ptr::null()), -1);
        reactor_capture_free(ptr::null_mut());
        assert_eq!(reactor_robot_destroy(ptr::null_mut()), 0);

        // A frame of a camera the robot did not publish: nothing is sent, and
        // the capture is consumed all the same.
        let wrist = CString::new("wrist").unwrap();
        assert_eq!(
            reactor_capture_frame(
                capture,
                wrist.as_ptr(),
                REACTOR_PIXEL_FORMAT_RGB8,
                4,
                2,
                pixels.as_ptr(),
                pixels.len(),
                ptr::null(),
                ptr::null_mut(),
            ),
            REACTOR_ROBOT_OK
        );
        error = ptr::null_mut();
        assert_eq!(
            reactor_robot_send(robot, capture, &mut error),
            REACTOR_ROBOT_UNKNOWN_CAMERA
        );
        assert!(take_message(error).contains("wrist"));

        // A capture that is never sent is freed.
        reactor_capture_free(reactor_robot_capture_begin(robot));

        assert_eq!(reactor_robot_destroy(robot), 0);
    }
}

#[test]
fn the_session_id_and_the_media_received_are_read_through_the_c_abi() {
    let (tx, rx) = mpsc::unbounded();
    let transport = Arc::new(PolicyTransport {
        events: tx,
        sent: Mutex::default(),
        frames: Mutex::default(),
        episodes: Mutex::default(),
        hold_set: AtomicBool::new(false),
        held_set: Mutex::default(),
        joins: AtomicUsize::new(0),
        steps: Mutex::default(),
    });
    let deps = ReactorDeps {
        http: Arc::new(LocalRuntime::default()) as SharedHttp,
        auth: Arc::new(StaticAuth(None)) as SharedAuth,
        platform: Arc::new(TokioPlatform::new()) as SharedPlatform,
        peer: transport.clone() as SharedPeer,
    };
    let media = Arc::new(MediaReceived::default());
    let config = RobotConfig::new(API_URL, "robot-echo").with_local(true);
    let robot = Box::into_raw(
        connect_with_media(config, deps, rx, Arc::clone(&media)).expect("the robot connects"),
    );
    unsafe {
        let id = reactor_robot_session_id(robot);
        assert_eq!(CStr::from_ptr(id).to_str().unwrap(), "sess_1");
        reactor_free_string(id);

        let (mut video, mut audio) = (u64::MAX, u64::MAX);
        let status = reactor_robot_media_received(robot, &mut video, &mut audio);
        assert_eq!(status, REACTOR_ROBOT_OK);
        assert_eq!(
            (video, audio),
            (0, 0),
            "a robot that resumed nothing got media"
        );

        // What the transport counts as it decodes frames.
        media.video_frame();
        media.video_frame();
        media.audio_frame();
        let status = reactor_robot_media_received(robot, &mut video, &mut audio);
        assert_eq!(status, REACTOR_ROBOT_OK);
        assert_eq!((video, audio), (2, 1));

        assert_eq!(
            reactor_robot_media_received(robot, ptr::null_mut(), &mut audio),
            REACTOR_ROBOT_INVALID_ARGUMENT
        );
        assert_eq!(
            reactor_robot_media_received(ptr::null_mut(), &mut video, &mut audio),
            REACTOR_ROBOT_INVALID_ARGUMENT
        );
        assert!(reactor_robot_session_id(ptr::null_mut()).is_null());

        assert_eq!(reactor_robot_destroy(robot), 0);
    }
}

#[test]
fn a_camera_the_model_does_not_declare_fails_connect_with_its_status() {
    let (robot, _transport) = connect(
        RobotConfig::new(API_URL, "robot-echo")
            .with_local(true)
            .with_cameras(["elbow"]),
    );
    let (status, message) = robot.expect_err("connect fails");
    assert_eq!(status, REACTOR_ROBOT_UNKNOWN_CAMERA);
    assert!(message.contains("elbow"), "{message}");
}

#[test]
fn a_config_that_does_not_parse_fails_connect_before_any_network() {
    for (raw, expected) in [
        ("{not json", "not JSON"),
        ("[]", "JSON object"),
        (r#"{"api_url": "http://localhost"}"#, "model"),
        (
            r#"{"api_url": "http://localhost", "model": "m", "colour": 1}"#,
            "colour",
        ),
        (
            r#"{"api_url": "http://localhost", "model": "m", "mode": "batched"}"#,
            "batched",
        ),
        (
            r#"{"api_url": "http://localhost", "model": "m", "set": {"": 1}}"#,
            "needs a name",
        ),
        (
            r#"{"api_url": "http://localhost", "model": "m", "set": [1]}"#,
            "expected a map",
        ),
        (
            r#"{"api_url": "http://localhost", "model": "m", "readers": [""]}"#,
            "no name",
        ),
        (
            r#"{"api_url": "http://localhost", "model": "m", "reconnect": {"tries": 3}}"#,
            "reconnect: unknown field `tries`",
        ),
        (
            r#"{"api_url": "http://localhost", "model": "m", "reconnect": "yes"}"#,
            "reconnect must be true, false or an object",
        ),
        (
            r#"{"api_url": "http://localhost", "model": "m", "action_timeout_ms": -1}"#,
            "expected u64",
        ),
    ] {
        let config = CString::new(raw).unwrap();
        let mut connect: *mut ReactorRobotConnect = ptr::null_mut();
        let mut error = ptr::null_mut();
        unsafe {
            let status = reactor_robot_connect(config.as_ptr(), &mut connect, &mut error);
            assert_eq!(status, REACTOR_ROBOT_INVALID_ARGUMENT, "{raw}");
            assert!(connect.is_null());
            let message = take_message(error);
            assert!(message.contains(expected), "{raw}: {message}");
        }
    }
    unsafe {
        let mut error = ptr::null_mut();
        let config = CString::new(r#"{"api_url": "x", "model": "m"}"#).unwrap();
        assert_eq!(
            reactor_robot_connect(config.as_ptr(), ptr::null_mut(), &mut error),
            REACTOR_ROBOT_INVALID_ARGUMENT
        );
        assert!(take_message(error).contains("connect_out"));
        assert_eq!(
            reactor_robot_connect(ptr::null(), ptr::null_mut(), ptr::null_mut()),
            REACTOR_ROBOT_INVALID_ARGUMENT
        );
    }
}

#[test]
fn a_pending_connect_hands_out_its_robot_once() {
    let (connect, _transport) = start_connect(
        RobotConfig::new(API_URL, "robot-echo").with_local(true),
        None,
    );
    unsafe {
        let mut robot = ptr::null_mut();
        let mut error = ptr::null_mut();
        let status = reactor_robot_connect_wait(connect, 5_000, &mut robot, &mut error);
        assert_eq!(status, REACTOR_ROBOT_OK);
        assert!(!robot.is_null());
        assert!(error.is_null());

        let mut again = ptr::null_mut();
        let status = reactor_robot_connect_wait(connect, 0, &mut again, &mut error);
        assert_eq!(status, REACTOR_ROBOT_INVALID_ARGUMENT);
        assert!(again.is_null());
        assert!(take_message(error).contains("already taken"));

        // Freeing the connect leaves the robot it handed out alone.
        reactor_robot_connect_free(connect);
        let session = reactor_robot_session_id(robot);
        assert!(!session.is_null());
        reactor_free_string(session);
        assert_eq!(reactor_robot_destroy(robot), 0);
    }
}

#[test]
fn a_failed_connect_reports_its_status_to_every_wait() {
    let (connect, _transport) = start_connect(
        RobotConfig::new(API_URL, "robot-echo")
            .with_local(true)
            .with_cameras(["elbow"]),
        None,
    );
    unsafe {
        for _ in 0..2 {
            let mut robot = ptr::null_mut();
            let mut error = ptr::null_mut();
            let status = reactor_robot_connect_wait(connect, 5_000, &mut robot, &mut error);
            assert_eq!(status, REACTOR_ROBOT_UNKNOWN_CAMERA);
            assert!(robot.is_null());
            assert!(take_message(error).contains("elbow"));
        }
        reactor_robot_connect_free(connect);
    }
}

#[test]
fn a_connect_still_trying_is_pending_until_it_is_cancelled() {
    let http = Arc::new(Unreachable(AtomicUsize::new(0)));
    let (connect, _transport) = start_connect(
        RobotConfig::new(API_URL, "robot-echo").with_local(true),
        Some(http.clone() as SharedHttp),
    );
    unsafe {
        let mut robot = ptr::null_mut();
        let mut error = ptr::null_mut();
        let status = reactor_robot_connect_wait(connect, 700, &mut robot, &mut error);
        assert_eq!(status, REACTOR_ROBOT_PENDING);
        assert!(take_message(error).contains("still running"));
        assert!(
            http.0.load(Ordering::SeqCst) > 1,
            "it tried again after the first refusal"
        );

        reactor_robot_connect_cancel(connect);
        reactor_robot_connect_cancel(ptr::null_mut());
        let mut error = ptr::null_mut();
        let status = reactor_robot_connect_wait(connect, 5_000, &mut robot, &mut error);
        assert_eq!(status, REACTOR_ROBOT_CANCELLED);
        assert!(robot.is_null());
        assert!(take_message(error).contains("cancelled"));

        reactor_robot_connect_free(connect);
        reactor_robot_connect_free(ptr::null_mut());
    }
}

#[test]
fn freeing_a_connect_still_running_cancels_it() {
    let http = Arc::new(Unreachable(AtomicUsize::new(0)));
    let (connect, _transport) = start_connect(
        RobotConfig::new(API_URL, "robot-echo").with_local(true),
        Some(http.clone() as SharedHttp),
    );
    std::thread::sleep(Duration::from_millis(100));
    unsafe { reactor_robot_connect_free(connect) };
    std::thread::sleep(Duration::from_millis(100));
    let tries = http.0.load(Ordering::SeqCst);
    std::thread::sleep(Duration::from_millis(1_000));
    assert_eq!(http.0.load(Ordering::SeqCst), tries, "nothing tries again");
}

/// `reactor_robot_connect_free` disconnects what the connect started exactly
/// once, wherever the connect stands. Freed long after it connected, the
/// robot nobody took is closed by free; freed at delays across the connect,
/// before the session starts, inside an attempt or as it completes, the
/// session it started is stopped once and never twice.
#[test]
fn freeing_a_connect_stops_the_session_it_started_exactly_once_wherever_it_stands() {
    let config = || RobotConfig::new(API_URL, "robot-echo").with_local(true);
    let mut delays: Vec<Option<Duration>> = vec![None];
    delays.extend((0..40).map(|i| Some(Duration::from_micros(i * 250))));
    for delay in delays {
        let runtime = Arc::new(LocalRuntime::default());
        let (connect, _transport) = start_connect(config(), Some(runtime.clone() as SharedHttp));
        match delay {
            // Long connected: its robot waits, unclaimed, for free to close.
            None => {
                wait_for("the session to start", || {
                    runtime.starts.load(Ordering::SeqCst) == 1
                });
                thread::sleep(Duration::from_millis(300));
            }
            Some(delay) => thread::sleep(delay),
        }
        unsafe { reactor_robot_connect_free(connect) };
        let started = || runtime.starts.load(Ordering::SeqCst);
        let stopped = || runtime.stops.load(Ordering::SeqCst);
        wait_for("every session started to stop", || stopped() >= started());
        thread::sleep(Duration::from_millis(50));
        assert!(started() <= 1, "{delay:?}: one session at most");
        assert_eq!(
            (started(), stopped()),
            (started(), started()),
            "{delay:?}: a session started is stopped exactly once"
        );
        if delay.is_none() {
            assert_eq!(stopped(), 1, "the unclaimed robot is disconnected");
        }
    }
}

#[test]
fn a_null_connect_or_robot_out_is_refused() {
    unsafe {
        let mut robot = ptr::null_mut();
        let mut error = ptr::null_mut();
        let status = reactor_robot_connect_wait(ptr::null_mut(), 0, &mut robot, &mut error);
        assert_eq!(status, REACTOR_ROBOT_INVALID_ARGUMENT);
        assert!(take_message(error).contains("connect is null"));

        let (connect, _transport) = start_connect(
            RobotConfig::new(API_URL, "robot-echo").with_local(true),
            None,
        );
        let status = reactor_robot_connect_wait(connect, 0, ptr::null_mut(), &mut error);
        assert_eq!(status, REACTOR_ROBOT_INVALID_ARGUMENT);
        assert!(take_message(error).contains("robot_out is null"));
        reactor_robot_connect_free(connect);
    }
}

/// What a capture's `on_done` was handed, copied out of the callback.
#[derive(Debug, Clone, PartialEq)]
struct Outcome {
    capture_time_us: i64,
    outcome: c_int,
    actions_capture_time_us: Option<i64>,
    answered_capture_time_us: i64,
    step: u64,
    episode_id: u64,
    message: String,
}

unsafe extern "C" fn record_outcome(raw: *const ReactorPendingOutcome, user_data: *mut c_void) {
    let outcomes = &*(user_data as *const Mutex<Vec<Outcome>>);
    let raw = &*raw;
    outcomes.lock().unwrap().push(Outcome {
        capture_time_us: raw.capture_time_us,
        outcome: raw.outcome,
        actions_capture_time_us: raw.actions.as_ref().map(|a| a.capture_time_us),
        answered_capture_time_us: raw.answered_capture_time_us,
        step: raw.step,
        episode_id: raw.episode_id,
        message: CStr::from_ptr(raw.message).to_str().unwrap().to_owned(),
    });
}

/// Sends an empty capture with `reactor_robot_send_pending`, its outcome
/// recorded in `outcomes`, and returns its stamp.
unsafe fn send_pending(robot: *mut ReactorRobot, outcomes: &Mutex<Vec<Outcome>>) -> i64 {
    let capture = reactor_robot_capture_begin(robot);
    let stamp = reactor_capture_time_us(capture);
    let mut error = ptr::null_mut();
    assert_eq!(
        reactor_robot_send_pending(
            robot,
            capture,
            Some(record_outcome),
            outcomes as *const _ as *mut c_void,
            &mut error,
        ),
        REACTOR_ROBOT_OK
    );
    stamp
}

fn outcome_of(outcomes: &Mutex<Vec<Outcome>>, stamp: i64) -> Outcome {
    wait_for("the capture's outcome", || {
        outcomes
            .lock()
            .unwrap()
            .iter()
            .any(|o| o.capture_time_us == stamp)
    });
    let outcomes = outcomes.lock().unwrap();
    let mine: Vec<_> = outcomes
        .iter()
        .filter(|o| o.capture_time_us == stamp)
        .collect();
    assert_eq!(mine.len(), 1, "on_done is called once per capture");
    mine[0].clone()
}

#[test]
fn each_capture_sent_pending_gets_its_native_outcome_through_the_c_abi() {
    let (robot, transport) = connected();
    // Leaked: the library may hold it until destroy returns.
    let outcomes: &'static Mutex<Vec<Outcome>> = Box::leak(Box::default());
    unsafe {
        // The model answers the newer of two captures: the older is skipped.
        let older = send_pending(robot, outcomes);
        thread::sleep(Duration::from_millis(1));
        let answered = send_pending(robot, outcomes);
        let mut message = actions(1);
        message["data"]["capture_time_us"] = json!(answered);
        transport.broadcast(message);
        let got = outcome_of(outcomes, answered);
        assert_eq!(got.outcome, REACTOR_PENDING_ACTIONS);
        assert_eq!(got.actions_capture_time_us, Some(answered));
        assert_eq!(got.message, "");
        let got = outcome_of(outcomes, older);
        assert_eq!(got.outcome, REACTOR_PENDING_SKIPPED);
        assert_eq!(got.answered_capture_time_us, answered);
        assert_eq!(got.actions_capture_time_us, None);

        // The policy fails on a capture's step.
        let failed = send_pending(robot, outcomes);
        transport.broadcast(json!({"type": "actions_failed", "data": {
            "step": 2, "capture_time_us": failed, "reason": "boom",
        }}));
        let got = outcome_of(outcomes, failed);
        assert_eq!(got.outcome, REACTOR_PENDING_FAILED);
        assert_eq!(got.step, 2);
        assert_eq!(got.message, "boom");

        // A chunk of an episode other than the one running is dropped.
        transport.broadcast(json!({"type": "episode_started", "data": {
            "episode_id": 1, "task": null, "seed": null, "metadata": {},
        }}));
        let other = send_pending(robot, outcomes);
        let mut message = actions(3);
        message["data"]["capture_time_us"] = json!(other);
        message["data"]["episode_id"] = json!(7);
        transport.broadcast(message);
        let got = outcome_of(outcomes, other);
        assert_eq!(got.outcome, REACTOR_PENDING_OTHER_EPISODE);
        assert_eq!(got.episode_id, 7);

        // A robot that loses its transport ends the captures still waiting.
        let lost = send_pending(robot, outcomes);
        transport
            .events
            .unbounded_send(PeerEvent::ConnectionStateChanged(
                PeerConnectionState::Failed,
            ))
            .unwrap();
        let got = outcome_of(outcomes, lost);
        assert_eq!(got.outcome, REACTOR_PENDING_DISCONNECTED);

        assert_eq!(reactor_robot_destroy(robot), 0);
    }
}

// ── The loop, its readers and the fields set ────────────────────────────

/// What a C reader hands back, and how it was called.
#[derive(Default)]
struct Reader {
    /// The frame it hands back, kept readable between calls.
    pixels: Mutex<Vec<u8>>,
    /// The state it hands back, kept readable between calls.
    state: Mutex<CString>,
    /// What it returns.
    status: Mutex<c_int>,
    calls: AtomicUsize,
    inside: AtomicBool,
    block: AtomicBool,
    release: AtomicBool,
}

impl Reader {
    fn new(status: c_int) -> Arc<Reader> {
        Arc::new(Reader {
            pixels: Mutex::new(vec![5; 2 * 2 * 3]),
            state: Mutex::new(CString::new(r#"{"q": [0.5]}"#).unwrap()),
            status: Mutex::new(status),
            ..Reader::default()
        })
    }

    fn enter(&self) -> c_int {
        self.inside.store(true, Ordering::SeqCst);
        while self.block.load(Ordering::SeqCst) && !self.release.load(Ordering::SeqCst) {
            thread::sleep(Duration::from_millis(1));
        }
        self.calls.fetch_add(1, Ordering::SeqCst);
        self.inside.store(false, Ordering::SeqCst);
        *self.status.lock().unwrap()
    }
}

unsafe extern "C" fn read_scene(frame: *mut ReactorRobotFrame, user_data: *mut c_void) -> c_int {
    let reader = &*(user_data as *const Reader);
    let status = reader.enter();
    let pixels = reader.pixels.lock().unwrap();
    *frame = ReactorRobotFrame {
        format: REACTOR_PIXEL_FORMAT_RGB8,
        width: 2,
        height: 2,
        data: pixels.as_ptr(),
        len: pixels.len(),
    };
    status
}

unsafe extern "C" fn read_state(json: *mut *const c_char, user_data: *mut c_void) -> c_int {
    let reader = &*(user_data as *const Reader);
    let status = reader.enter();
    *json = reader.state.lock().unwrap().as_ptr();
    status
}

/// Reads `reactor_robot_run_stats` of `robot`.
unsafe fn run_stats(robot: *mut ReactorRobot) -> Value {
    let mut json = ptr::null_mut();
    let mut error = ptr::null_mut();
    assert_eq!(
        reactor_robot_run_stats(robot, &mut json, &mut error),
        REACTOR_ROBOT_OK
    );
    let stats = serde_json::from_str(CStr::from_ptr(json).to_str().unwrap()).unwrap();
    reactor_free_string(json);
    stats
}

#[test]
fn the_c_readers_feed_the_loop_until_it_stops() {
    let (robot, transport) = connected();
    let scene = Reader::new(1);
    let state = Reader::new(1);
    unsafe {
        assert_eq!(run_stats(robot), Value::Null, "nothing ran yet");
        let mut error = ptr::null_mut();
        // No reader yet, and no rate from this model.
        assert_eq!(
            reactor_robot_start(robot, 50.0, &mut error),
            REACTOR_ROBOT_INVALID_ARGUMENT
        );
        assert!(take_message(error).contains("no camera or state reader"));

        let name = CString::new("scene").unwrap();
        assert_eq!(
            reactor_robot_camera(
                robot,
                name.as_ptr(),
                Some(read_scene),
                Arc::as_ptr(&scene) as *mut c_void,
                ptr::null_mut(),
            ),
            REACTOR_ROBOT_OK
        );
        assert_eq!(
            reactor_robot_state(
                robot,
                Some(read_state),
                Arc::as_ptr(&state) as *mut c_void,
                ptr::null_mut(),
            ),
            REACTOR_ROBOT_OK
        );
        let mut error = ptr::null_mut();
        assert_eq!(
            reactor_robot_start(robot, 0.0, &mut error),
            REACTOR_ROBOT_INVALID_ARGUMENT,
            "0 asks for the model's rate, which it does not state"
        );
        assert!(take_message(error).contains("pass hz"));
        assert_eq!(
            reactor_robot_start(robot, 100.0, ptr::null_mut()),
            REACTOR_ROBOT_OK
        );
        let mut error = ptr::null_mut();
        assert_eq!(
            reactor_robot_start(robot, 100.0, &mut error),
            REACTOR_ROBOT_INVALID_ARGUMENT
        );
        assert!(take_message(error).contains("already runs"));

        wait_for("five observations", || {
            transport
                .sent
                .lock()
                .unwrap()
                .iter()
                .filter(|m| m["type"] == "observe")
                .count()
                >= 5
        });
        let observe = transport
            .sent
            .lock()
            .unwrap()
            .iter()
            .find(|m| m["type"] == "observe")
            .cloned()
            .unwrap();
        assert_eq!(observe["data"]["state"], json!({"q": [0.5]}));
        let stats = run_stats(robot);
        assert_eq!(stats["running"], json!(true));
        assert_eq!(stats["hz"], json!(100.0));
        assert_eq!(stats["readers"][0]["kind"], "camera");
        assert_eq!(stats["readers"][0]["name"], "scene");
        assert_eq!(stats["readers"][1]["kind"], "state");
        assert_eq!(stats["readers"][1]["name"], Value::Null);
        assert!(stats["readers"][0]["read"].as_u64().unwrap() > 0);

        assert_eq!(reactor_robot_stop(robot), REACTOR_ROBOT_OK);
        wait_for("the run to end", || {
            run_stats(robot)["running"] == json!(false)
        });

        // A reader that fails is counted, and the run goes on.
        *scene.status.lock().unwrap() = -1;
        *state.status.lock().unwrap() = 0;
        assert_eq!(
            reactor_robot_start(robot, 100.0, ptr::null_mut()),
            REACTOR_ROBOT_OK
        );
        wait_for("a failed read", || {
            run_stats(robot)["readers"][0]["failed"].as_u64().unwrap() > 0
        });
        assert_eq!(run_stats(robot)["readers"][0]["read"], json!(0));
        assert_eq!(reactor_robot_destroy(robot), 0);
    }
}

#[test]
fn destroy_waits_for_a_reader_in_flight_and_none_reads_after() {
    let (robot, _transport) = connected();
    let scene = Reader::new(1);
    scene.block.store(true, Ordering::SeqCst);
    unsafe {
        let name = CString::new("scene").unwrap();
        reactor_robot_camera(
            robot,
            name.as_ptr(),
            Some(read_scene),
            Arc::as_ptr(&scene) as *mut c_void,
            ptr::null_mut(),
        );
        assert_eq!(
            reactor_robot_start(robot, 100.0, ptr::null_mut()),
            REACTOR_ROBOT_OK
        );
    }
    wait_for("the reader to be entered", || {
        scene.inside.load(Ordering::SeqCst)
    });
    let robot_addr = robot as usize;
    let returned = Arc::new(AtomicBool::new(false));
    let flag = returned.clone();
    let destroyer = thread::spawn(move || {
        let status = unsafe { reactor_robot_destroy(robot_addr as *mut ReactorRobot) };
        flag.store(true, Ordering::SeqCst);
        status
    });
    thread::sleep(Duration::from_millis(200));
    assert!(
        !returned.load(Ordering::SeqCst),
        "destroy returned while a reader was still running"
    );
    scene.release.store(true, Ordering::SeqCst);
    assert_eq!(destroyer.join().unwrap(), 0);
    let calls = scene.calls.load(Ordering::SeqCst);
    thread::sleep(Duration::from_millis(100));
    assert_eq!(scene.calls.load(Ordering::SeqCst), calls, "no read after 0");
}

#[test]
fn a_reader_for_a_camera_the_model_lacks_fails_the_connect_naming_its_cameras() {
    let registration = Registration {
        readers: vec!["elbow".into()],
        fields: vec![],
    };
    let config = RobotConfig::new(API_URL, "robot-echo").with_local(true);
    let (connect, _transport) = start_registered(config, &registration, None);
    unsafe {
        let mut robot = ptr::null_mut();
        let mut error = ptr::null_mut();
        let status = reactor_robot_connect_wait(connect, 5_000, &mut robot, &mut error);
        assert_eq!(status, REACTOR_ROBOT_UNKNOWN_CAMERA);
        assert!(robot.is_null());
        let message = take_message(error);
        assert!(
            message.contains(r#"no camera "elbow"; its cameras are ["scene"]"#),
            "{message}"
        );
        reactor_robot_connect_free(connect);
    }
}

#[test]
fn fields_named_in_the_config_are_set_as_it_connects_and_set_sends_more() {
    let registration = Registration {
        readers: vec!["scene".into()],
        fields: vec![("task".into(), json!("pick the cube"))],
    };
    let config = RobotConfig::new(API_URL, "robot-echo").with_local(true);
    let (connect, transport) = start_registered(config, &registration, None);
    unsafe {
        let mut robot = ptr::null_mut();
        let status = reactor_robot_connect_wait(connect, 5_000, &mut robot, ptr::null_mut());
        assert_eq!(status, REACTOR_ROBOT_OK);
        reactor_robot_connect_free(connect);
        let sets = || -> Vec<Value> {
            transport
                .sent
                .lock()
                .unwrap()
                .iter()
                .filter(|m| m["type"] == "set_task")
                .map(|m| m["data"].clone())
                .collect()
        };
        assert_eq!(sets(), [json!({"task": "pick the cube"})]);

        let fields = CString::new(r#"{"task": "place it"}"#).unwrap();
        assert_eq!(
            reactor_robot_set(robot, fields.as_ptr(), ptr::null_mut()),
            REACTOR_ROBOT_OK
        );
        assert_eq!(sets().last(), Some(&json!({"task": "place it"})));

        for (raw, status, expected) in [
            ("[1]", REACTOR_ROBOT_INVALID_ARGUMENT, "JSON object"),
            (r#"{"": 1}"#, REACTOR_ROBOT_INVALID_ARGUMENT, "needs a name"),
            (r#"{"color": "red"}"#, REACTOR_ROBOT_CORE_ERROR, "set_color"),
        ] {
            let fields = CString::new(raw).unwrap();
            let mut error = ptr::null_mut();
            assert_eq!(
                reactor_robot_set(robot, fields.as_ptr(), &mut error),
                status,
                "{raw}"
            );
            let message = take_message(error);
            assert!(message.contains(expected), "{raw}: {message}");
        }
        assert_eq!(reactor_robot_destroy(robot), 0);
    }
}

#[test]
fn send_pending_refuses_what_send_refuses_and_then_never_calls_back() {
    let (robot, _transport) = connected();
    let outcomes: &'static Mutex<Vec<Outcome>> = Box::leak(Box::default());
    unsafe {
        let mut error = ptr::null_mut();
        assert_eq!(
            reactor_robot_send_pending(
                robot,
                ptr::null_mut(),
                Some(record_outcome),
                outcomes as *const _ as *mut c_void,
                &mut error,
            ),
            REACTOR_ROBOT_INVALID_ARGUMENT
        );
        reactor_free_string(error);

        // Sent, then the robot is destroyed: nothing calls back after that.
        let stamp = send_pending(robot, outcomes);
        assert_eq!(reactor_robot_destroy(robot), 0);
        thread::sleep(Duration::from_millis(50));
        assert!(outcomes
            .lock()
            .unwrap()
            .iter()
            .all(|o| o.capture_time_us != stamp));
    }
}

#[test]
fn the_run_entry_points_refuse_null_arguments() {
    unsafe {
        let mut error = ptr::null_mut();
        let name = CString::new("scene").unwrap();
        assert_eq!(
            reactor_robot_camera(
                ptr::null_mut(),
                name.as_ptr(),
                Some(read_scene),
                ptr::null_mut(),
                &mut error
            ),
            REACTOR_ROBOT_INVALID_ARGUMENT
        );
        assert!(take_message(error).contains("robot"));
        assert_eq!(
            reactor_robot_state(
                ptr::null_mut(),
                Some(read_state),
                ptr::null_mut(),
                ptr::null_mut()
            ),
            REACTOR_ROBOT_INVALID_ARGUMENT
        );
        assert_eq!(
            reactor_robot_start(ptr::null_mut(), 10.0, ptr::null_mut()),
            REACTOR_ROBOT_INVALID_ARGUMENT
        );
        assert_eq!(
            reactor_robot_stop(ptr::null_mut()),
            REACTOR_ROBOT_INVALID_ARGUMENT
        );
        assert_eq!(
            reactor_robot_run_stats(ptr::null_mut(), ptr::null_mut(), ptr::null_mut()),
            REACTOR_ROBOT_INVALID_ARGUMENT
        );
        assert_eq!(
            reactor_robot_set(ptr::null_mut(), name.as_ptr(), ptr::null_mut()),
            REACTOR_ROBOT_INVALID_ARGUMENT
        );
    }
    let (robot, _transport) = connected();
    unsafe {
        let mut error = ptr::null_mut();
        let name = CString::new("scene").unwrap();
        assert_eq!(
            reactor_robot_camera(robot, name.as_ptr(), None, ptr::null_mut(), &mut error),
            REACTOR_ROBOT_INVALID_ARGUMENT
        );
        assert!(take_message(error).contains("callback"));
        assert_eq!(
            reactor_robot_camera(
                robot,
                ptr::null(),
                Some(read_scene),
                ptr::null_mut(),
                ptr::null_mut()
            ),
            REACTOR_ROBOT_INVALID_ARGUMENT
        );
        assert_eq!(
            reactor_robot_run_stats(robot, ptr::null_mut(), ptr::null_mut()),
            REACTOR_ROBOT_INVALID_ARGUMENT
        );
        assert_eq!(reactor_robot_destroy(robot), 0);
    }
}

#[test]
fn a_stopped_run_still_runs_until_its_last_tick_ends_and_run_wait_waits_for_that() {
    let (robot, _transport) = connected();
    let scene = Reader::new(1);
    scene.block.store(true, Ordering::SeqCst);
    unsafe {
        let name = CString::new("scene").unwrap();
        reactor_robot_camera(
            robot,
            name.as_ptr(),
            Some(read_scene),
            Arc::as_ptr(&scene) as *mut c_void,
            ptr::null_mut(),
        );
        let mut error = ptr::null_mut();
        assert_eq!(
            reactor_robot_run_wait(robot, 0, &mut error),
            REACTOR_ROBOT_OK,
            "nothing ran: nothing to wait for"
        );
        // At 0.5 Hz a tick waits a second for its reader, which is held.
        assert_eq!(
            reactor_robot_start(robot, 0.5, ptr::null_mut()),
            REACTOR_ROBOT_OK
        );
        wait_for("the reader to be entered", || {
            scene.inside.load(Ordering::SeqCst)
        });
        assert_eq!(reactor_robot_stop(robot), REACTOR_ROBOT_OK);
        assert_eq!(
            run_stats(robot)["running"],
            json!(true),
            "asked to stop, its tick still runs"
        );
        let mut error = ptr::null_mut();
        assert_eq!(
            reactor_robot_run_wait(robot, 50, &mut error),
            REACTOR_ROBOT_PENDING
        );
        assert!(take_message(error).contains("still running"));

        scene.release.store(true, Ordering::SeqCst);
        assert_eq!(
            reactor_robot_run_wait(robot, 5_000, ptr::null_mut()),
            REACTOR_ROBOT_OK
        );
        let stats = run_stats(robot);
        assert_eq!(stats["running"], json!(false));
        assert_eq!(stats["readers"][0]["read"], json!(1), "{stats}");
        assert_eq!(stats["sent"], json!(1), "the held tick sent: {stats}");
        assert_eq!(
            reactor_robot_run_wait(ptr::null_mut(), 0, ptr::null_mut()),
            REACTOR_ROBOT_INVALID_ARGUMENT
        );
        assert_eq!(reactor_robot_destroy(robot), 0);
    }
}

#[test]
fn a_set_begun_through_the_c_abi_waits_its_turn_and_cancels_at_once() {
    let (robot, transport) = connected();
    let sets = || -> Vec<Value> {
        transport
            .sent
            .lock()
            .unwrap()
            .iter()
            .filter(|m| m["type"] == "set_task")
            .map(|m| m["data"]["task"].clone())
            .collect()
    };
    unsafe {
        transport.hold_set.store(true, Ordering::SeqCst);
        let pick = CString::new(r#"{"task": "pick"}"#).unwrap();
        let place = CString::new(r#"{"task": "place"}"#).unwrap();
        let mut first = ptr::null_mut();
        let mut second = ptr::null_mut();
        assert_eq!(
            reactor_robot_set_begin(robot, pick.as_ptr(), &mut first, ptr::null_mut()),
            REACTOR_ROBOT_OK
        );
        assert_eq!(
            reactor_robot_set_begin(robot, place.as_ptr(), &mut second, ptr::null_mut()),
            REACTOR_ROBOT_OK
        );
        wait_for("the first set to reach the model", || sets().len() == 1);
        let mut error = ptr::null_mut();
        assert_eq!(
            reactor_robot_set_wait(first, 50, &mut error),
            REACTOR_ROBOT_PENDING
        );
        take_message(error);
        assert_eq!(sets(), [json!("pick")], "the second waits its turn");

        // Cancelled, the first stops waiting for its answer, still held, and
        // the second goes.
        reactor_robot_set_cancel(first);
        let mut error = ptr::null_mut();
        assert_eq!(
            reactor_robot_set_wait(first, 5_000, &mut error),
            REACTOR_ROBOT_CANCELLED
        );
        take_message(error);
        assert_eq!(
            reactor_robot_set_wait(second, 5_000, ptr::null_mut()),
            REACTOR_ROBOT_OK
        );
        assert_eq!(sets(), [json!("pick"), json!("place")]);
        reactor_robot_set_free(first);
        reactor_robot_set_free(second);

        let mut set = ptr::null_mut();
        let mut error = ptr::null_mut();
        let not_object = CString::new("[1]").unwrap();
        assert_eq!(
            reactor_robot_set_begin(robot, not_object.as_ptr(), &mut set, &mut error),
            REACTOR_ROBOT_INVALID_ARGUMENT
        );
        assert!(set.is_null());
        assert!(take_message(error).contains("JSON object"));
        assert_eq!(
            reactor_robot_set_wait(ptr::null_mut(), 0, ptr::null_mut()),
            REACTOR_ROBOT_INVALID_ARGUMENT
        );
        reactor_robot_set_cancel(ptr::null_mut());
        reactor_robot_set_free(ptr::null_mut());
        assert_eq!(reactor_robot_destroy(robot), 0);
    }
}

/// `(step, index, values, due_us)` of a row played.
type PlayedRow = (u64, usize, Vec<f64>, i64);

/// What the playback, hold and connection callbacks copied out of each call.
#[derive(Default)]
struct Followed {
    /// Each row played.
    rows: Mutex<Vec<PlayedRow>>,
    /// `(reason, last_step, detail)` of each hold.
    holds: Mutex<Vec<(String, i64, Option<String>)>>,
    /// `(state, attempt, session_id)` of each step of the connection.
    connection: Mutex<Vec<(String, u32, Option<String>)>>,
}

unsafe fn text(s: *const c_char) -> Option<String> {
    (!s.is_null()).then(|| CStr::from_ptr(s).to_str().unwrap().to_owned())
}

unsafe extern "C" fn play_row(row: *const ReactorRobotActionRow, user_data: *mut c_void) {
    let followed = &*(user_data as *const Followed);
    let r = &*row;
    let values = std::slice::from_raw_parts(r.values, r.columns).to_vec();
    assert_eq!(r.rows, 2);
    followed
        .rows
        .lock()
        .unwrap()
        .push((r.step, r.index, values, r.due_us));
}

unsafe extern "C" fn heard_hold(hold: *const ReactorRobotHold, user_data: *mut c_void) {
    let followed = &*(user_data as *const Followed);
    let h = &*hold;
    followed
        .holds
        .lock()
        .unwrap()
        .push((text(h.reason).unwrap(), h.last_step, text(h.detail)));
}

unsafe extern "C" fn heard_connection(
    event: *const ReactorRobotConnectionEvent,
    user_data: *mut c_void,
) {
    let followed = &*(user_data as *const Followed);
    let e = &*event;
    followed.connection.lock().unwrap().push((
        text(e.state).unwrap(),
        e.attempt,
        text(e.session_id),
    ));
}

/// An `actions` message of `step` with two rows, captured now on the robot's
/// clock, so both are due within 40 ms.
fn due_now(step: u64) -> Value {
    json!({"type": "actions", "data": {
        "step": step,
        "capture_time_us": reactor_robot_clock_now_us(),
        "chunk": [[step as f64, 0.5], [step as f64 + 0.25, 0.75]],
        "dt_ms": 20.0,
        "generate_ms": 4.0,
        "observation_age_ms": 6.0,
    }})
}

#[test]
fn a_robot_that_loses_its_connection_holds_reconnects_and_plays_on_through_the_c_abi() {
    let quick = ReconnectConfig {
        initial_ms: 5,
        max_ms: 20,
        max_attempts: None,
    };
    let (robot, transport) = connect(
        RobotConfig::new(API_URL, "robot-echo")
            .with_local(true)
            .with_action_timeout_ms(None)
            .with_reconnect(Some(quick)),
    );
    let robot = robot.expect("the robot connects");
    let followed = Box::new(Followed::default());
    let user_data = &*followed as *const Followed as *mut c_void;
    unsafe {
        assert_eq!(
            reactor_robot_execute(robot, Some(play_row), user_data),
            REACTOR_ROBOT_OK
        );
        assert_eq!(
            reactor_robot_on_hold(robot, Some(heard_hold), user_data),
            REACTOR_ROBOT_OK
        );
        assert_eq!(
            reactor_robot_on_connection(robot, Some(heard_connection), user_data),
            REACTOR_ROBOT_OK
        );
    }
    transport.broadcast(due_now(0));
    wait_for("the first chunk to play", || {
        followed.rows.lock().unwrap().len() == 2
    });
    {
        let rows = followed.rows.lock().unwrap();
        assert_eq!(
            (rows[0].0, rows[0].1, rows[0].2.clone()),
            (0, 0, vec![0.0, 0.5])
        );
        assert_eq!(
            (rows[1].0, rows[1].1, rows[1].2.clone()),
            (0, 1, vec![0.25, 0.75])
        );
        assert_eq!(rows[1].3 - rows[0].3, 20_000, "dt_ms apart");
    }
    assert_eq!(transport.joins.load(Ordering::SeqCst), 1);

    // The link drops: the robot holds, then comes back on the same session,
    // joined again.
    let _ = transport
        .events
        .unbounded_send(PeerEvent::ConnectionStateChanged(
            PeerConnectionState::Failed,
        ));
    wait_for("the reconnect", || {
        let connection = followed.connection.lock().unwrap();
        connection
            .last()
            .is_some_and(|(state, _, _)| state == "reconnected")
    });
    assert_eq!(
        *followed.holds.lock().unwrap(),
        [("disconnected".to_string(), 0, None)]
    );
    // The first connect's `connected` may come before the callback was set.
    let mut connection = followed.connection.lock().unwrap().clone();
    connection.retain(|(state, _, _)| state != "connected");
    assert_eq!(
        connection[0],
        ("disconnected".into(), 0, Some("sess_1".into()))
    );
    assert_eq!(connection[1].0, "reconnecting");
    assert_eq!(connection[1].1, 1);
    let back = connection.last().unwrap();
    assert_eq!(back.2.as_deref(), Some("sess_1"));
    assert_eq!(transport.joins.load(Ordering::SeqCst), 2);
    unsafe {
        let id = reactor_robot_session_id(robot);
        assert_eq!(text(id).as_deref(), Some("sess_1"));
        reactor_free_string(id);
    }

    // The next chunk ends the hold and plays.
    transport.broadcast(due_now(1));
    wait_for("the chunk after the reconnect to play", || {
        followed.rows.lock().unwrap().len() == 4
    });
    assert_eq!(followed.holds.lock().unwrap().len(), 1);

    unsafe { assert_eq!(reactor_robot_destroy(robot), 0) };
    // No step of the connection is heard once the robot is gone.
    let heard = followed.connection.lock().unwrap().len();
    thread::sleep(Duration::from_millis(50));
    assert_eq!(followed.connection.lock().unwrap().len(), heard);
}

#[test]
fn the_playback_hold_and_connection_entry_points_refuse_null_arguments() {
    let (robot, _transport) = connected();
    unsafe {
        assert_eq!(
            reactor_robot_execute(ptr::null_mut(), Some(play_row), ptr::null_mut()),
            REACTOR_ROBOT_INVALID_ARGUMENT
        );
        assert_eq!(
            reactor_robot_execute(robot, None, ptr::null_mut()),
            REACTOR_ROBOT_INVALID_ARGUMENT
        );
        assert_eq!(
            reactor_robot_on_hold(ptr::null_mut(), None, ptr::null_mut()),
            REACTOR_ROBOT_INVALID_ARGUMENT
        );
        assert_eq!(
            reactor_robot_on_connection(ptr::null_mut(), None, ptr::null_mut()),
            REACTOR_ROBOT_INVALID_ARGUMENT
        );
        // Null stops delivery.
        assert_eq!(
            reactor_robot_on_hold(robot, None, ptr::null_mut()),
            REACTOR_ROBOT_OK
        );
        assert_eq!(
            reactor_robot_on_connection(robot, None, ptr::null_mut()),
            REACTOR_ROBOT_OK
        );
        assert_eq!(reactor_robot_destroy(robot), 0);
    }
}
