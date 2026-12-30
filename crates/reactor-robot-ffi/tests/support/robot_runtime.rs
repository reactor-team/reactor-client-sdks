//! The runtime the robot's C ABI tests run against, played in-process.
//!
//! [`LocalRuntime`] answers the local HTTP API and the WebRTC signaling, and
//! [`PolicyTransport`] stands in for the peer connection, answering the
//! control channel as the runtime does and sending the model's messages on
//! the data channel. A robot is connected through `connect_with_deps`, the
//! core of `reactor_robot_connect` with the transport left to the caller.
#![allow(dead_code, unused_imports)]

pub use std::ffi::{CStr, CString};
pub use std::os::raw::{c_char, c_int, c_void};
pub use std::ptr;
pub use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
pub use std::sync::{Arc, Mutex};
pub use std::thread;
pub use std::time::{Duration, Instant};

pub use futures::channel::mpsc;
pub use prost::Message as _;
pub use reactor_core::error::CoreError;
pub use reactor_core::http::{HttpClient, HttpRequest, HttpResponse, Method, StaticAuth};
pub use reactor_core::peer::{PeerConnectionState, PeerEvent, PeerTransport, PreparedOffer};
pub use reactor_core::protocol::session::TrackCapability;
pub use reactor_core::protocol::webrtc::IceServer;
pub use reactor_core::protocol::wire::struct_convert::{struct_to_value, value_to_struct};
pub use reactor_core::protocol::wire::v1::common::MessageKind;
pub use reactor_core::protocol::wire::v1::control::{
    control_client_message, control_server_message, ControlClientMessage, ControlServerMessage,
};
pub use reactor_core::protocol::wire::v1::data::{
    data_client_message, data_server_message, DataClientMessage, DataServerMessage,
};
pub use reactor_core::protocol::wire::v1::model::ModelMessage;
pub use reactor_core::protocol::wire::v1::platform::ModelSchema;
pub use reactor_core::protocol::wire::v1::step::StepResult;
pub use reactor_core::protocol::wire::v1::track::PublishTrackResponse;
pub use reactor_core::reactor::ReactorDeps;
pub use reactor_core::runtime::TokioPlatform;
pub use reactor_core::{SharedAuth, SharedHttp, SharedPeer, SharedPlatform};
pub use reactor_robot::{Mode, ReconnectConfig, RobotConfig};
pub use reactor_robot_ffi::robot::{
    connect_with_deps, connect_with_media, MediaReceived, Registration, REACTOR_PENDING_ACTIONS,
    REACTOR_PENDING_DISCONNECTED, REACTOR_PENDING_FAILED, REACTOR_PENDING_NO_ACTIONS,
    REACTOR_PENDING_OTHER_EPISODE, REACTOR_PENDING_SKIPPED, REACTOR_PIXEL_FORMAT_RGB8,
    REACTOR_ROBOT_CANCELLED, REACTOR_ROBOT_CORE_ERROR, REACTOR_ROBOT_INVALID_ARGUMENT,
    REACTOR_ROBOT_NOT_CONNECTED, REACTOR_ROBOT_OK, REACTOR_ROBOT_PENDING, REACTOR_ROBOT_ROW_PLAYED,
    REACTOR_ROBOT_UNKNOWN_CAMERA,
};
pub use reactor_robot_ffi::{
    reactor_capture_frame, reactor_capture_free, reactor_capture_state_json,
    reactor_capture_time_us, reactor_episode_run_free, reactor_episode_run_wait,
    reactor_robot_camera, reactor_robot_capture_begin, reactor_robot_clock_now_us,
    reactor_robot_connect, reactor_robot_connect_cancel, reactor_robot_connect_free,
    reactor_robot_connect_wait, reactor_robot_destroy, reactor_robot_end_episode,
    reactor_robot_end_episode_with, reactor_robot_episode_record, reactor_robot_episode_run,
    reactor_robot_episode_steps, reactor_robot_execute, reactor_robot_free_string,
    reactor_robot_halt, reactor_robot_halted, reactor_robot_media_received,
    reactor_robot_on_actions, reactor_robot_on_connection, reactor_robot_on_episode,
    reactor_robot_on_hold, reactor_robot_resume, reactor_robot_run_stats, reactor_robot_run_wait,
    reactor_robot_send, reactor_robot_send_pending, reactor_robot_session_id, reactor_robot_set,
    reactor_robot_set_begin, reactor_robot_set_cancel, reactor_robot_set_free,
    reactor_robot_set_wait, reactor_robot_start, reactor_robot_start_episode, reactor_robot_state,
    reactor_robot_stop, ReactorEpisodeRun, ReactorPendingOutcome, ReactorRobot,
    ReactorRobotActionRow, ReactorRobotActions, ReactorRobotConnect, ReactorRobotConnectionEvent,
    ReactorRobotFrame, ReactorRobotHold,
};
pub use serde_json::{json, Value};

pub const API_URL: &str = "http://localhost:8080";

/// A local runtime's HTTP API and signaling, serving one session of a model
/// with one camera, `scene`. Like a real one, it keeps the session's step
/// results under the `session_id` the client started it with, while
/// transport goes through its own id, `sess_1`.
#[derive(Default)]
pub struct LocalRuntime {
    pub results_id: Mutex<Option<String>>,
    /// How many sessions were started, and how many stopped.
    pub starts: AtomicUsize,
    pub stops: AtomicUsize,
}

/// What the routes below call the id the robot started its session under.
pub const RESULTS_ID: &str = "minted";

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
pub struct PolicyTransport {
    pub events: mpsc::UnboundedSender<PeerEvent>,
    /// Model messages the robot sent on the data channel.
    pub sent: Mutex<Vec<Value>>,
    /// Each camera frame handed to its encoder, with its capture stamp.
    pub frames: Mutex<Vec<(String, i64)>>,
    /// Episodes started in the session, and whether the newest still runs.
    pub episodes: Mutex<(u64, bool)>,
    /// Whether to hold the answer to the next `set_*`, and the request id of
    /// the one held.
    pub hold_set: AtomicBool,
    pub held_set: Mutex<Option<String>>,
    /// The `join`s the robot sent, one per connection.
    pub joins: AtomicUsize,
    /// The commands of each step request the robot sent, in order.
    pub steps: Mutex<Vec<Vec<Value>>>,
}

impl PolicyTransport {
    /// Answers the request `request_id` with no body.
    pub fn acknowledge(&self, request_id: &str) {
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
    pub fn answer(&self, request_id: &str, message: &Value) {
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
    pub fn episode_command(&self, request_id: &str, command: &str, data: &Value) {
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
    pub fn broadcast(&self, message: Value) {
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
    /// `observe` call names, or nothing when the state there says
    /// `no_actions`, and fails when it says `fail`.
    pub fn step(&self, request_id: &str, commands: Vec<Value>) {
        let step = {
            let mut steps = self.steps.lock().unwrap();
            steps.push(commands.clone());
            steps.len() as u64
        };
        let observed = commands
            .iter()
            .find(|c| c["type"] == "observe")
            .map(|c| c["data"].clone())
            .unwrap_or(Value::Null);
        let says = |key: &str| observed["state"][key] == true;
        let mut data = actions(step - 1)["data"].clone();
        data["capture_time_us"] = observed["capture_time_us"].clone();
        let answered = !says("no_actions") && !says("fail");
        let encoded = DataServerMessage {
            request_id: request_id.into(),
            kind: MessageKind::Response as i32,
            payload: Some(data_server_message::Payload::StepResult(StepResult {
                step,
                data: answered.then(|| serde_json::to_vec(&data).unwrap()),
                error: says("fail").then(|| "boom".into()),
                ..Default::default()
            })),
        }
        .encode_to_vec();
        let _ = self
            .events
            .unbounded_send(PeerEvent::DataChannelMessage(encoded));
    }

    /// Answers the `join` request `request_id` as a robot policy does.
    pub fn joined(&self, request_id: &str, role: &Value) {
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
        let answer = match message.payload {
            Some(control_client_message::Payload::PublishTrack(publish)) => {
                control_server_message::Payload::PublishTrack(PublishTrackResponse {
                    name: publish.name,
                })
            }
            // An empty schema reads as a model that does not declare its state.
            Some(control_client_message::Payload::RequestSchema(_)) => {
                control_server_message::Payload::ModelSchema(ModelSchema::default())
            }
            _ => return Ok(()),
        };
        let reply = ControlServerMessage {
            request_id: message.request_id,
            kind: MessageKind::Response as i32,
            payload: Some(answer),
        };
        let _ = self
            .events
            .unbounded_send(PeerEvent::ControlChannelMessage(reply.encode_to_vec()));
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
pub fn connect(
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
pub fn start_connect(
    config: RobotConfig,
    http: Option<SharedHttp>,
) -> (*mut ReactorRobotConnect, Arc<PolicyTransport>) {
    start_registered(config, &Registration::default(), http)
}

/// [`start_connect`] for a robot that registered `registration`.
pub fn start_registered(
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
pub struct Unreachable(pub AtomicUsize);

#[reactor_core::async_trait]
impl HttpClient for Unreachable {
    async fn request(&self, _: HttpRequest) -> Result<HttpResponse, CoreError> {
        self.0.fetch_add(1, Ordering::SeqCst);
        Err(CoreError::Http("connection refused".into()))
    }
}

pub fn connected() -> (*mut ReactorRobot, Arc<PolicyTransport>) {
    let (robot, transport) = connect(RobotConfig::new(API_URL, "robot-echo").with_local(true));
    (robot.expect("the robot connects"), transport)
}

pub fn actions(step: u64) -> Value {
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

pub fn wait_for(what: &str, done: impl Fn() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(5);
    while !done() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        thread::sleep(Duration::from_millis(2));
    }
}

/// Takes the message a call stored in `error_out`, releasing it.
pub unsafe fn take_message(error: *mut c_char) -> String {
    assert!(!error.is_null(), "a failed call stores a message");
    let message = CStr::from_ptr(error).to_str().unwrap().to_owned();
    reactor_robot_free_string(error);
    message
}
