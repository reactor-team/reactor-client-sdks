//! A connected [`Robot`] running episodes for an evaluation: `run_episode`
//! until the episode ends, by the model, another client or the robot's own
//! `max_steps`, and `run_episodes`, a number of them in a row with a hook
//! before each, one summary per episode with its result, steps and duration.
//!
//! The runtime is played in-process: [`LocalRuntime`] answers the local HTTP
//! API and the WebRTC signaling, and [`PolicyTransport`] stands in for the
//! peer connection, answering the data channel as a robot policy with
//! explicit episodes does: one chunk for every observation while an episode
//! runs, and each boundary announced to every client before it replies to
//! the command.

// Only its `reply` is used: this model's `joined` lists the episode commands
// for a robot.
#[allow(dead_code)]
mod support;

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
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
use reactor_core::runtime::Platform;
use reactor_core::{BoxFut, SharedAuth, SharedHttp, SharedPeer, SharedPlatform};
use reactor_robot::{
    CancelToken, EpisodeError, EpisodeStart, EpisodeSummary, Robot, RobotConfig, RunEpisodesError,
    Spawner,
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

/// The running episode, as the runtime keeps it.
struct Running {
    id: u64,
    steps: u64,
    started: Instant,
}

/// The model's episodes and steps.
#[derive(Default)]
struct Policy {
    /// How many episodes started in the session; the newest one's id.
    started: u64,
    running: Option<Running>,
    /// Steps run in the session.
    step: u64,
    /// The model's own limit on an episode's steps, like a policy class's
    /// `max_episode_steps`.
    max_episode_steps: Option<u64>,
}

/// The peer connection to the runtime.
struct PolicyTransport {
    events: mpsc::UnboundedSender<PeerEvent>,
    policy: Mutex<Policy>,
    /// Every episode command the robot sent, with its data.
    commands: Mutex<Vec<(String, Value)>>,
    /// Whether another client ends the running episode, as `success`, just
    /// before each `end_episode` reaches the model.
    other_ends_first: AtomicBool,
    /// Whether the next `end_episode` is never answered.
    hold_next_end: AtomicBool,
    /// Whether the next `end_episode` is refused.
    refuse_next_end: AtomicBool,
    /// Error codes to refuse upcoming `end_episode` calls with, in order.
    refuse_end_codes: Mutex<VecDeque<&'static str>>,
}

impl PolicyTransport {
    fn send_server(
        &self,
        request_id: &str,
        kind: MessageKind,
        payload: Option<data_server_message::Payload>,
    ) {
        let encoded = DataServerMessage {
            request_id: request_id.into(),
            kind: kind as i32,
            payload,
        }
        .encode_to_vec();
        let _ = self
            .events
            .unbounded_send(PeerEvent::DataChannelMessage(encoded));
    }

    /// Sends `message` from the model, as the runtime broadcasts it.
    fn broadcast(&self, message: Value) {
        self.send_server(
            "",
            MessageKind::Notification,
            Some(data_server_message::Payload::Message(ModelMessage {
                r#type: message["type"].as_str().unwrap().into(),
                data: value_to_struct(message["data"].clone()),
            })),
        );
    }

    fn acknowledge(&self, request_id: &str) {
        self.send_server(request_id, MessageKind::Response, None);
    }

    fn refuse(&self, request_id: &str, code: &str) {
        self.send_server(
            request_id,
            MessageKind::Response,
            Some(data_server_message::Payload::Error(WireError {
                code: code.into(),
                message: format!("refused: {code}"),
                ..Default::default()
            })),
        );
    }

    /// Ends the running episode with `result`, by `by`, and tells every
    /// client: what ended it is its reason unless it succeeded.
    fn finish(&self, policy: &mut Policy, result: &str, by: &str) {
        let running = policy.running.take().expect("an episode runs");
        self.broadcast(json!({"type": "episode_ended", "data": {
            "episode_id": running.id,
            "result": result,
            "reason": if result == "success" { None } else { Some(by) },
            "detail": null,
            "steps": running.steps,
            "duration_ms": running.started.elapsed().as_secs_f64() * 1000.0,
        }}));
    }

    /// Ends the running episode as another client does, with `result`.
    fn end_by_another_client(&self, result: &str) {
        let mut policy = self.policy.lock().unwrap();
        self.finish(&mut policy, result, "end_episode");
    }

    /// One step on an observation: a chunk of the running episode, if any.
    fn step(&self, capture_time_us: Value) {
        let mut policy = self.policy.lock().unwrap();
        let step = policy.step;
        let Some(running) = policy.running.as_mut() else {
            return;
        };
        running.steps += 1;
        let (id, episode_step, steps) = (running.id, running.steps - 1, running.steps);
        policy.step += 1;
        self.broadcast(json!({"type": "actions", "data": {
            "step": step,
            "capture_time_us": capture_time_us,
            "episode_id": id,
            "episode_step": episode_step,
            "chunk": [[0.1, 0.2]],
            "dt_ms": 20.0,
            "names": null,
            "extra": {},
            "generate_ms": 1.0,
            "observation_age_ms": 1.0,
        }}));
        if policy.max_episode_steps.is_some_and(|max| steps >= max) {
            self.finish(&mut policy, "aborted", "max_episode_steps");
        }
    }

    fn commands(&self) -> Vec<(String, Value)> {
        self.commands.lock().unwrap().clone()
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
        let id = message.request_id;
        let data = command.data.map(struct_to_value).unwrap_or(Value::Null);
        match command.r#type.as_str() {
            "join" => support::reply(
                &self.events,
                &id,
                "joined",
                json!({
                    "role": data["role"],
                    "step": true,
                    "commands": ["join", "observe", "start_episode", "end_episode"],
                }),
            ),
            "observe" => self.step(data["capture_time_us"].clone()),
            "start_episode" => {
                self.commands
                    .lock()
                    .unwrap()
                    .push(("start_episode".into(), data.clone()));
                let mut policy = self.policy.lock().unwrap();
                if policy.running.is_some() {
                    self.refuse(&id, "episode_running");
                    return Ok(());
                }
                policy.started += 1;
                policy.running = Some(Running {
                    id: policy.started,
                    steps: 0,
                    started: Instant::now(),
                });
                let started = json!({
                    "episode_id": policy.started,
                    "task": data.get("task").cloned().unwrap_or(Value::Null),
                    "seed": data.get("seed").cloned().unwrap_or(Value::Null),
                    "metadata": data.get("metadata").cloned().unwrap_or(json!({})),
                });
                // Announced to every client, and the sender's reply.
                self.broadcast(json!({"type": "episode_started", "data": started.clone()}));
                support::reply(&self.events, &id, "episode_started", started);
            }
            "end_episode" => {
                self.commands
                    .lock()
                    .unwrap()
                    .push(("end_episode".into(), data.clone()));
                if self.hold_next_end.swap(false, Ordering::SeqCst) {
                    return Ok(());
                }
                if let Some(code) = self.refuse_end_codes.lock().unwrap().pop_front() {
                    self.refuse(&id, code);
                    return Ok(());
                }
                if self.refuse_next_end.swap(false, Ordering::SeqCst) {
                    self.refuse(&id, "internal_error");
                    return Ok(());
                }
                let mut policy = self.policy.lock().unwrap();
                if self.other_ends_first.load(Ordering::SeqCst) && policy.running.is_some() {
                    self.finish(&mut policy, "success", "end_episode");
                }
                if policy.running.is_none() {
                    self.refuse(&id, "no_episode");
                    return Ok(());
                }
                let result = data
                    .get("result")
                    .and_then(Value::as_str)
                    .unwrap_or("aborted")
                    .to_owned();
                self.finish(&mut policy, &result, "end_episode");
                self.acknowledge(&id);
            }
            _ => self.acknowledge(&id),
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

/// A robot streaming its state, one capture a millisecond, until dropped.
struct Streaming {
    stop: Arc<AtomicBool>,
}

impl Streaming {
    fn start(robot: &Arc<Robot>) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let (robot, flag) = (Arc::clone(robot), Arc::clone(&stop));
        tokio::spawn(async move {
            while !flag.load(Ordering::Relaxed) {
                let mut capture = robot.capture();
                capture.state(json!({"q": [0.0, 1.0]})).unwrap();
                // Refused once the robot disconnected; the loop just stops
                // mattering then.
                let _ = robot.send(capture);
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        });
        Self { stop }
    }
}

impl Drop for Streaming {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

/// A connected robot on the transport, with the transport's events fed to it
/// in order, and an actions callback set.
async fn connected(max_episode_steps: Option<u64>) -> (Arc<Robot>, Arc<PolicyTransport>) {
    connected_with(max_episode_steps, true).await
}

async fn connected_with(
    max_episode_steps: Option<u64>,
    with_callback: bool,
) -> (Arc<Robot>, Arc<PolicyTransport>) {
    let (tx, mut rx) = mpsc::unbounded();
    let transport = Arc::new(PolicyTransport {
        events: tx,
        policy: Mutex::new(Policy {
            max_episode_steps,
            ..Policy::default()
        }),
        commands: Mutex::default(),
        other_ends_first: AtomicBool::new(false),
        hold_next_end: AtomicBool::new(false),
        refuse_next_end: AtomicBool::new(false),
        refuse_end_codes: Mutex::default(),
    });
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
    if with_callback {
        robot.on_actions(|_| {});
    }
    tokio::time::timeout(Duration::from_secs(5), robot.connect())
        .await
        .expect("connect() must not hang")
        .unwrap();
    (robot, transport)
}

/// `what`, which must finish within five seconds.
async fn within<T>(what: &str, future: impl std::future::Future<Output = T>) -> T {
    tokio::time::timeout(Duration::from_secs(5), future)
        .await
        .unwrap_or_else(|_| panic!("timed out waiting for {what}"))
}

#[tokio::test(flavor = "multi_thread")]
async fn run_episodes_runs_count_episodes_each_with_its_result_steps_and_duration() {
    let (robot, transport) = connected(None).await;
    let _streaming = Streaming::start(&robot);
    let set_up = Arc::new(Mutex::new(Vec::new()));
    let before_each = {
        let set_up = Arc::clone(&set_up);
        let robot = Arc::clone(&robot);
        move |index: usize| {
            // The scene is set between episodes: none runs.
            assert_eq!(robot.running_episode(), None);
            set_up.lock().unwrap().push(index);
            Ok::<(), String>(())
        }
    };
    let start = EpisodeStart::new().with_task("pick the cube");
    let results = within(
        "run_episodes()",
        robot.run_episodes(&start, 3, before_each, Some(4), &CancelToken::new()),
    )
    .await
    .unwrap();

    assert_eq!(*set_up.lock().unwrap(), [0, 1, 2]);
    assert_eq!(results.len(), 3);
    for (index, result) in results.iter().enumerate() {
        assert_eq!(result.episode.id, index as u64 + 1);
        assert_eq!(result.episode.task.as_deref(), Some("pick the cube"));
        // Ended by the robot with a plain end_episode, which the model
        // reports as aborted.
        assert!(result.reached_max_steps, "{result:?}");
        assert_eq!(result.result, "aborted");
        assert!(result.steps >= 4, "{result:?}");
        assert!(result.duration_ms > 0.0, "{result:?}");
    }
    let commands: Vec<String> = transport.commands().into_iter().map(|c| c.0).collect();
    assert_eq!(
        commands,
        [
            "start_episode",
            "end_episode",
            "start_episode",
            "end_episode",
            "start_episode",
            "end_episode"
        ]
    );
    assert_eq!(transport.commands()[1].1, json!({"episode_id": 1.0}));
    assert_eq!(robot.running_episode(), None);
    robot.disconnect().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn the_first_before_each_error_stops_run_episodes_and_its_episode_never_starts() {
    let (robot, transport) = connected(None).await;
    let _streaming = Streaming::start(&robot);
    let mut called = Vec::new();
    let before_each = |index: usize| {
        called.push(index);
        if index == 1 {
            Err("the scene could not be reset")
        } else {
            Ok(())
        }
    };
    let error = within(
        "run_episodes()",
        robot.run_episodes(
            &EpisodeStart::new(),
            3,
            before_each,
            Some(2),
            &CancelToken::new(),
        ),
    )
    .await
    .unwrap_err();

    match error.error {
        RunEpisodesError::BeforeEach { index, error } => {
            assert_eq!((index, error), (1, "the scene could not be reset"));
        }
        other => panic!("expected the error of before_each(1), got {other:?}"),
    }
    // Episode 0 finished before the error, and is kept; nothing was aborted.
    assert_eq!(error.finished.len(), 1);
    assert_eq!(error.finished[0].episode.id, 1);
    assert_eq!(error.aborted, None);
    assert_eq!(called, [0, 1], "no episode after the error is set up");
    let commands: Vec<String> = transport.commands().into_iter().map(|c| c.0).collect();
    assert_eq!(
        commands,
        ["start_episode", "end_episode"],
        "episode 0 ran; episode 1 never started"
    );
    assert_eq!(robot.running_episode(), None);
    robot.disconnect().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn an_episode_error_stops_run_episodes() {
    let (robot, transport) = connected(None).await;
    robot.disconnect().await;
    let mut called = 0;
    let error = within(
        "run_episodes()",
        robot.run_episodes(
            &EpisodeStart::new(),
            3,
            |_| {
                called += 1;
                Ok::<(), String>(())
            },
            None,
            &CancelToken::new(),
        ),
    )
    .await
    .unwrap_err();
    assert!(
        matches!(
            error.error,
            RunEpisodesError::Episode(EpisodeError::Command(_))
        ),
        "{error:?}"
    );
    assert!(error.finished.is_empty());
    assert_eq!(error.aborted, None, "no episode started");
    assert_eq!(called, 1, "the loop stops at the first episode that fails");
    assert!(transport.commands().is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn an_error_in_episode_3_of_5_keeps_episodes_1_and_2_and_aborts_episode_3() {
    let (robot, transport) = connected(None).await;
    let _streaming = Streaming::start(&robot);
    let before_each = {
        let transport = Arc::clone(&transport);
        move |index: usize| {
            if index == 2 {
                // The robot's end_episode at max_steps fails, so run_episode
                // fails with episode 3 still running.
                transport.refuse_next_end.store(true, Ordering::SeqCst);
            }
            Ok::<(), String>(())
        }
    };
    let stopped = within(
        "run_episodes()",
        robot.run_episodes(
            &EpisodeStart::new(),
            5,
            before_each,
            Some(2),
            &CancelToken::new(),
        ),
    )
    .await
    .unwrap_err();

    assert!(
        matches!(
            stopped.error,
            RunEpisodesError::Episode(EpisodeError::Command(_))
        ),
        "{stopped:?}"
    );
    let ids: Vec<u64> = stopped.finished.iter().map(|s| s.episode.id).collect();
    assert_eq!(ids, [1, 2], "the episodes that finished are kept");
    assert_eq!(stopped.aborted, Some(3));
    let commands = transport.commands();
    let names: Vec<&str> = commands.iter().map(|c| c.0.as_str()).collect();
    assert_eq!(
        names,
        [
            "start_episode",
            "end_episode",
            "start_episode",
            "end_episode",
            "start_episode",
            "end_episode",
            "end_episode",
        ]
    );
    assert_eq!(
        commands.last().unwrap().1,
        json!({"episode_id": 3.0, "result": "aborted"})
    );
    assert_eq!(robot.running_episode(), None);
    assert!(transport.policy.lock().unwrap().running.is_none());
    robot.disconnect().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_failed_abort_preserves_the_original_error_and_finished_episodes() {
    let (robot, transport) = connected(None).await;
    let _streaming = Streaming::start(&robot);
    let before_each = {
        let transport = Arc::clone(&transport);
        move |index: usize| {
            if index == 1 {
                // First refusal fails run_episode at max_steps; second fails
                // the best-effort abort_episode cleanup.
                let mut codes = transport.refuse_end_codes.lock().unwrap();
                codes.push_back("max_steps_refused");
                codes.push_back("abort_refused");
            }
            Ok::<(), String>(())
        }
    };
    let stopped = within(
        "run_episodes()",
        robot.run_episodes(
            &EpisodeStart::new(),
            4,
            before_each,
            Some(2),
            &CancelToken::new(),
        ),
    )
    .await
    .unwrap_err();

    assert!(
        matches!(
            stopped.error,
            RunEpisodesError::Episode(EpisodeError::Command(_))
        ),
        "{stopped:?}"
    );
    let message = stopped.error.to_string();
    assert!(
        message.contains("max_steps_refused"),
        "expected original error, got {message}"
    );
    assert!(
        !message.contains("abort_refused"),
        "abort error must not replace the original error, got {message}"
    );
    let ids: Vec<u64> = stopped.finished.iter().map(|s| s.episode.id).collect();
    assert_eq!(ids, [1], "the episode that finished is kept");
    assert_eq!(stopped.aborted, None);
    assert_eq!(robot.running_episode(), Some(2));
    assert!(transport.policy.lock().unwrap().running.is_some());
    robot.disconnect().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_cancel_during_an_episode_ends_it_as_aborted_and_starts_no_other() {
    let (robot, transport) = connected(None).await;
    let cancel = CancelToken::new();
    let running = {
        let (robot, cancel) = (Arc::clone(&robot), cancel.clone());
        tokio::spawn(async move {
            robot
                .run_episodes(
                    &EpisodeStart::new(),
                    3,
                    |_| Ok::<(), String>(()),
                    None,
                    &cancel,
                )
                .await
        })
    };
    // Without captures the policy never steps and nothing ends the episode:
    // it runs until the cancel.
    until("episode 1 to start", || robot.running_episode() == Some(1)).await;
    cancel.cancel();
    let stopped = within("run_episodes()", running)
        .await
        .unwrap()
        .unwrap_err();

    assert!(
        matches!(stopped.error, RunEpisodesError::Cancelled),
        "{stopped:?}"
    );
    assert!(stopped.finished.is_empty());
    assert_eq!(stopped.aborted, Some(1));
    assert_eq!(
        transport.commands(),
        [
            ("start_episode".to_string(), json!({})),
            (
                "end_episode".to_string(),
                json!({"episode_id": 1.0, "result": "aborted"})
            ),
        ]
    );
    assert_eq!(robot.running_episode(), None);
    robot.disconnect().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_run_cancelled_before_it_starts_runs_no_episode() {
    let (robot, transport) = connected(None).await;
    let cancel = CancelToken::new();
    cancel.cancel();
    let stopped = within(
        "run_episodes()",
        robot.run_episodes(
            &EpisodeStart::new(),
            3,
            |_| -> Result<(), String> { panic!("no scene is set") },
            None,
            &cancel,
        ),
    )
    .await
    .unwrap_err();
    assert!(matches!(stopped.error, RunEpisodesError::Cancelled));
    assert_eq!((stopped.finished.len(), stopped.aborted), (0, None));
    assert!(transport.commands().is_empty());
    robot.disconnect().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn an_episode_the_model_ends_returns_how_it_ended_and_is_not_ended_again() {
    let (robot, transport) = connected(Some(3)).await;
    let _streaming = Streaming::start(&robot);
    let episode = robot.start_episode(&EpisodeStart::new()).await.unwrap();
    let result = within("run_episode()", robot.run_episode(episode.id, None))
        .await
        .unwrap();
    assert_eq!(
        result,
        EpisodeSummary {
            episode,
            result: "aborted".into(),
            steps: 3,
            duration_ms: result.duration_ms,
            reached_max_steps: false,
        }
    );
    assert_eq!(transport.commands().len(), 1, "{:?}", transport.commands());

    // The model's step limit is below the robot's: the model ends it first.
    let next = robot.start_episode(&EpisodeStart::new()).await.unwrap();
    let result = within("run_episode()", robot.run_episode(next.id, Some(50)))
        .await
        .unwrap();
    assert_eq!((result.steps, result.reached_max_steps), (3, false));
    robot.disconnect().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn an_episode_another_client_ends_returns_the_result_it_declared() {
    let (robot, transport) = connected(None).await;
    let episode = robot.start_episode(&EpisodeStart::new()).await.unwrap();
    let running = {
        let robot = Arc::clone(&robot);
        tokio::spawn(async move { robot.run_episode(episode.id, Some(1_000)).await })
    };
    tokio::time::sleep(Duration::from_millis(20)).await;
    assert!(!running.is_finished());
    transport.end_by_another_client("success");
    let result = within("run_episode()", running).await.unwrap().unwrap();
    assert_eq!(result.result, "success");
    assert!(!result.reached_max_steps);
    assert_eq!(result.steps, 0);

    // Run again once it ended, it returns at once with the same result.
    assert_eq!(
        within("run_episode()", robot.run_episode(1, Some(1_000)))
            .await
            .unwrap(),
        result
    );
    robot.disconnect().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn an_episode_the_robot_never_heard_of_is_not_run() {
    let (robot, _) = connected(None).await;
    assert!(matches!(
        robot.run_episode(1, None).await,
        Err(EpisodeError::NotRunning { id: 1 })
    ));
    let first = robot.start_episode(&EpisodeStart::new()).await.unwrap();
    robot.end_episode(first.id, false).await.unwrap().unwrap();
    let second = robot.start_episode(&EpisodeStart::new()).await.unwrap();
    // The first ended before the second started: it is no longer the newest.
    assert!(matches!(
        robot.run_episode(first.id, None).await,
        Err(EpisodeError::NotRunning { id: 1 })
    ));
    robot.end_episode(second.id, false).await.unwrap().unwrap();
    robot.disconnect().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_robot_that_disconnects_stops_running_its_episode() {
    let (robot, _) = connected(None).await;
    let episode = robot.start_episode(&EpisodeStart::new()).await.unwrap();
    let running = {
        let robot = Arc::clone(&robot);
        tokio::spawn(async move { robot.run_episode(episode.id, None).await })
    };
    tokio::time::sleep(Duration::from_millis(20)).await;
    robot.disconnect().await;
    match within("run_episode()", running).await.unwrap() {
        Err(EpisodeError::Disconnected { id }) => assert_eq!(id, episode.id),
        other => panic!("expected Disconnected, got {other:?}"),
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_malformed_episode_boundary_ends_the_run_with_an_error() {
    let (robot, transport) = connected(None).await;
    let episode = robot.start_episode(&EpisodeStart::new()).await.unwrap();
    let running = {
        let robot = Arc::clone(&robot);
        tokio::spawn(async move { robot.run_episode(episode.id, None).await })
    };
    tokio::time::sleep(Duration::from_millis(20)).await;
    transport.broadcast(json!({"type": "episode_ended", "data": {"episode_id": "one"}}));
    let result = within("run_episode()", running).await.unwrap();
    assert!(
        matches!(result, Err(EpisodeError::Malformed { .. })),
        "{result:?}"
    );
    robot.disconnect().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn actions_no_callback_took_do_not_count_toward_max_steps() {
    let (robot, transport) = connected_with(None, false).await;
    let episode = robot.start_episode(&EpisodeStart::new()).await.unwrap();
    for n in 0..3 {
        transport.step(json!(n));
    }
    tokio::time::sleep(Duration::from_millis(50)).await;
    let running = {
        let robot = Arc::clone(&robot);
        tokio::spawn(async move { robot.run_episode(episode.id, Some(3)).await })
    };
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(
        !running.is_finished(),
        "no callback played those three chunks, so the episode has not reached 3 steps"
    );
    running.abort();
    robot.disconnect().await;
}

/// Runs episode `id` for at most `max_steps` on a task of its own.
fn spawn_run(
    robot: &Arc<Robot>,
    id: u64,
    max_steps: u64,
) -> tokio::task::JoinHandle<Result<EpisodeSummary, EpisodeError>> {
    let robot = Arc::clone(robot);
    tokio::spawn(async move { robot.run_episode(id, Some(max_steps)).await })
}

#[tokio::test(flavor = "multi_thread")]
async fn of_concurrent_runs_of_an_episode_only_the_one_that_ended_it_reached_max_steps() {
    for limits in [[3, 3], [3, 5]] {
        let (robot, transport) = connected(None).await;
        let episode = robot.start_episode(&EpisodeStart::new()).await.unwrap();
        let runs = limits.map(|max| spawn_run(&robot, episode.id, max));
        let _streaming = Streaming::start(&robot);
        let mut reached = Vec::new();
        for run in runs {
            let result = within("run_episode()", run).await.unwrap().unwrap();
            assert_eq!(result.result, "aborted", "{limits:?}: {result:?}");
            reached.push(result.reached_max_steps);
        }
        assert_eq!(
            reached.iter().filter(|r| **r).count(),
            1,
            "{limits:?}: {reached:?}"
        );
        let ends = transport
            .commands()
            .iter()
            .filter(|c| c.0 == "end_episode")
            .count();
        assert_eq!(ends, 1, "{limits:?}: {:?}", transport.commands());
        robot.disconnect().await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_run_whose_close_another_client_beat_did_not_reach_max_steps() {
    let (robot, transport) = connected(None).await;
    transport.other_ends_first.store(true, Ordering::SeqCst);
    let episode = robot.start_episode(&EpisodeStart::new()).await.unwrap();
    let run = spawn_run(&robot, episode.id, 3);
    let _streaming = Streaming::start(&robot);
    let result = within("run_episode()", run).await.unwrap().unwrap();
    assert_eq!(result.result, "success");
    assert!(!result.reached_max_steps, "{result:?}");
    robot.disconnect().await;
}

/// Spawns the robot's background work on the test's runtime.
fn spawner() -> Spawner {
    Arc::new(|future| {
        tokio::spawn(future);
    })
}

/// The `end_episode` commands the robot sent.
fn ends(transport: &PolicyTransport) -> usize {
    transport
        .commands()
        .iter()
        .filter(|c| c.0 == "end_episode")
        .count()
}

/// Waits until `done` holds, for at most five seconds.
async fn until(what: &str, done: impl Fn() -> bool) {
    within(what, async {
        while !done() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_run_dropped_while_its_close_is_in_flight_still_ends_the_episode() {
    let (robot, transport) = connected(None).await;
    robot.set_spawner(spawner());
    transport.hold_next_end.store(true, Ordering::SeqCst);
    let episode = robot.start_episode(&EpisodeStart::new()).await.unwrap();
    let run = spawn_run(&robot, episode.id, 3);
    let _streaming = Streaming::start(&robot);
    until("the run's end_episode", || ends(&transport) == 1).await;

    // The caller gives up on the run while its end_episode is unanswered.
    run.abort();

    until("the background end", || robot.running_episode().is_none()).await;
    assert_eq!(ends(&transport), 2, "{:?}", transport.commands());
    robot.disconnect().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_run_whose_close_failed_ends_the_episode_in_the_background() {
    let (robot, transport) = connected(None).await;
    robot.set_spawner(spawner());
    transport.refuse_next_end.store(true, Ordering::SeqCst);
    let episode = robot.start_episode(&EpisodeStart::new()).await.unwrap();
    let run = spawn_run(&robot, episode.id, 3);
    let _streaming = Streaming::start(&robot);

    let failed = within("run_episode()", run).await.unwrap();
    assert!(
        matches!(failed, Err(EpisodeError::Command(_))),
        "{failed:?}"
    );

    until("the background end", || robot.running_episode().is_none()).await;
    assert_eq!(ends(&transport), 2, "{:?}", transport.commands());
    robot.disconnect().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn without_a_spawner_a_dropped_run_leaves_its_episode_running() {
    let (robot, transport) = connected(None).await;
    transport.hold_next_end.store(true, Ordering::SeqCst);
    let episode = robot.start_episode(&EpisodeStart::new()).await.unwrap();
    let run = spawn_run(&robot, episode.id, 3);
    let _streaming = Streaming::start(&robot);
    until("the run's end_episode", || ends(&transport) == 1).await;

    run.abort();
    tokio::time::sleep(Duration::from_millis(100)).await;

    assert_eq!(robot.running_episode(), Some(episode.id));
    assert_eq!(ends(&transport), 1);
    robot.disconnect().await;
}
