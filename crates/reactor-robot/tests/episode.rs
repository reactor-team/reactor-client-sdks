//! A connected [`Robot`] running episodes: `start_episode` with its task,
//! seed and metadata, `end_episode` with `aborted`, and no chunk of an
//! episode other than the one running ever reaching the actions callback.
//!
//! The runtime is played in-process: [`LocalRuntime`] answers the local HTTP
//! API and the WebRTC signaling, and [`PolicyTransport`] stands in for the
//! peer connection, answering the data channel as a robot policy with
//! explicit episodes does: it announces each boundary to every client before
//! it replies to the command.

// Only its `reply` is used: this model's `joined` lists the episode commands
// for a robot.
#[allow(dead_code)]
mod support;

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
    ActionRow, Actions, CommandError, EpisodeEnd, EpisodeError, EpisodeMessage, EpisodeResult,
    EpisodeStart, Robot, RobotConfig, RobotError,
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

/// The model's episodes, as the runtime keeps them.
#[derive(Default)]
struct Episodes {
    /// How many started in the session; the newest one's id.
    started: u64,
    running: bool,
}

/// The peer connection to the runtime.
struct PolicyTransport {
    events: mpsc::UnboundedSender<PeerEvent>,
    episodes: Mutex<Episodes>,
    /// Every episode command the robot sent, with its data.
    commands: Mutex<Vec<(String, Value)>>,
    /// Whether another client starts an episode and ends it right after
    /// each `end_episode`, its boundaries on their way before the reply.
    others_between: AtomicBool,
}

impl PolicyTransport {
    fn send_server(
        &self,
        request_id: &str,
        kind: MessageKind,
        payload: data_server_message::Payload,
    ) {
        let encoded = DataServerMessage {
            request_id: request_id.into(),
            kind: kind as i32,
            payload: Some(payload),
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
            data_server_message::Payload::Message(ModelMessage {
                r#type: message["type"].as_str().unwrap().into(),
                data: value_to_struct(message["data"].clone()),
            }),
        );
    }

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

    fn refuse(&self, request_id: &str, code: &str) {
        self.send_server(
            request_id,
            MessageKind::Response,
            data_server_message::Payload::Error(WireError {
                code: code.into(),
                message: format!("refused: {code}"),
                ..Default::default()
            }),
        );
    }

    /// Ends the running episode as the runtime does on its own, by the
    /// model's step limit.
    fn end_by_the_model(&self) {
        let mut episodes = self.episodes.lock().unwrap();
        episodes.running = false;
        self.broadcast(ended(episodes.started, "max_episode_steps"));
    }

    /// Another client ends the running episode and starts the next, both
    /// before the robot hears of either.
    fn replace_unheard(&self) {
        let mut episodes = self.episodes.lock().unwrap();
        episodes.started += 1;
        episodes.running = true;
    }

    fn commands(&self) -> Vec<(String, Value)> {
        self.commands.lock().unwrap().clone()
    }
}

fn ended(id: u64, result: &str) -> Value {
    json!({"type": "episode_ended", "data": {
        "episode_id": id, "result": result, "steps": 3, "duration_ms": 150.0,
    }})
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
            "start_episode" => {
                self.commands
                    .lock()
                    .unwrap()
                    .push(("start_episode".into(), data.clone()));
                let mut episodes = self.episodes.lock().unwrap();
                if episodes.running {
                    self.refuse(&id, "episode_running");
                    return Ok(());
                }
                episodes.started += 1;
                episodes.running = true;
                let started = json!({
                    "episode_id": episodes.started,
                    "task": data.get("task").cloned().unwrap_or(Value::Null),
                    "seed": data.get("seed").cloned().unwrap_or(Value::Null),
                    "metadata": data.get("metadata").cloned().unwrap_or(json!({})),
                });
                // Announced to every client, and the sender's reply.
                self.broadcast(json!({"type": "episode_started", "data": started.clone()}));
                if self.others_between.load(Ordering::SeqCst) {
                    // Another client ends it and starts the next before the
                    // reply leaves.
                    self.broadcast(ended(episodes.started, "aborted"));
                    episodes.started += 1;
                    self.broadcast(json!({"type": "episode_started", "data": {
                        "episode_id": episodes.started, "task": null, "seed": null,
                        "metadata": {},
                    }}));
                }
                support::reply(&self.events, &id, "episode_started", started);
            }
            "end_episode" => {
                self.commands
                    .lock()
                    .unwrap()
                    .push(("end_episode".into(), data.clone()));
                let mut episodes = self.episodes.lock().unwrap();
                // A JSON number crosses the wire as a double.
                let named = data.get("episode_id").and_then(Value::as_f64);
                if !episodes.running || named.is_some_and(|n| n != episodes.started as f64) {
                    self.refuse(&id, "no_episode");
                    return Ok(());
                }
                episodes.running = false;
                // As the runtime does: an end that declares nothing is aborted.
                let result = data.get("result").and_then(Value::as_str);
                let mut end = ended(episodes.started, result.unwrap_or("aborted"));
                end["data"]["detail"] = data.get("detail").cloned().unwrap_or(Value::Null);
                self.broadcast(end);
                if self.others_between.load(Ordering::SeqCst) {
                    episodes.started += 1;
                    self.broadcast(json!({"type": "episode_started", "data": {
                        "episode_id": episodes.started, "task": null, "seed": null,
                        "metadata": {},
                    }}));
                    self.broadcast(ended(episodes.started, "reset"));
                }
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

/// A connected robot on the transport, with the transport's events fed to
/// it in order, and the actions it hands on.
async fn connected() -> (Arc<Robot>, Arc<PolicyTransport>, Arc<Mutex<Vec<Actions>>>) {
    let (tx, mut rx) = mpsc::unbounded();
    let transport = Arc::new(PolicyTransport {
        events: tx,
        episodes: Mutex::default(),
        commands: Mutex::default(),
        others_between: AtomicBool::new(false),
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
    let seen = Arc::new(Mutex::new(Vec::new()));
    let sink = Arc::clone(&seen);
    robot.on_actions(move |a| sink.lock().unwrap().push(a));
    tokio::time::timeout(Duration::from_secs(5), robot.connect())
        .await
        .expect("connect() must not hang")
        .unwrap();
    (robot, transport, seen)
}

fn actions(step: u64, episode_id: u64) -> Value {
    json!({"type": "actions", "data": {
        "step": step,
        "capture_time_us": 1_000_000 + step * 33_000,
        "episode_id": episode_id,
        "episode_step": 0,
        "chunk": [[step as f64, 0.5]],
        "dt_ms": 20.0,
        "names": null,
        "extra": {},
        "generate_ms": 4.0,
        "observation_age_ms": 6.0,
    }})
}

fn steps(seen: &Mutex<Vec<Actions>>) -> Vec<(u64, Option<u64>)> {
    seen.lock()
        .unwrap()
        .iter()
        .map(|a| (a.step, a.episode_id))
        .collect()
}

async fn wait_for(what: &str, done: impl Fn() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(5);
    while !done() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        tokio::time::sleep(Duration::from_millis(2)).await;
    }
}

/// Lets every message sent so far reach the actions thread: a marker step of
/// the running episode is the last to arrive.
async fn settle(
    transport: &PolicyTransport,
    seen: &Mutex<Vec<Actions>>,
    marker: u64,
    episode: u64,
) {
    transport.broadcast(actions(marker, episode));
    wait_for("the marker step", || {
        steps(seen).last().map(|s| s.0) == Some(marker)
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn start_episode_sends_its_fields_and_returns_the_episode_the_model_announced() {
    let (robot, transport, _) = connected().await;
    let metadata = json!({"operator": "a"}).as_object().unwrap().clone();
    let start = EpisodeStart::new()
        .with_task("pick the cube")
        .with_seed(7)
        .with_metadata(metadata.clone());
    let episode = robot.start_episode(&start).await.unwrap();
    assert_eq!(episode.id, 1);
    assert_eq!(episode.task.as_deref(), Some("pick the cube"));
    assert_eq!(episode.seed, Some(7));
    assert_eq!(episode.metadata, metadata);
    assert_eq!(robot.running_episode(), Some(1));
    assert_eq!(
        transport.commands(),
        [(
            "start_episode".to_string(),
            // The wire carries numbers with no integer type.
            json!({"task": "pick the cube", "seed": 7.0, "metadata": {"operator": "a"}})
        )]
    );

    // A second start while it runs is the model's to refuse.
    match robot.start_episode(&EpisodeStart::new()).await {
        Err(EpisodeError::Command(CommandError::Core(CoreError::CommandRequest {
            code, ..
        }))) => assert_eq!(code, "episode_running"),
        other => panic!("expected episode_running, got {other:?}"),
    }

    let ended = robot.end_episode(1, false).await.unwrap().unwrap();
    assert_eq!((ended.id, ended.result.as_str()), (1, "aborted"));
    assert_eq!(robot.running_episode(), None);

    // An episode with nothing asked of it sends no field at all.
    let episode = robot.start_episode(&EpisodeStart::new()).await.unwrap();
    assert_eq!(episode.id, 2);
    assert_eq!(transport.commands().last().unwrap().1, json!({}));
    robot.disconnect().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn end_episode_with_aborted_ends_it_as_aborted() {
    let (robot, transport, _) = connected().await;
    let episode = robot.start_episode(&EpisodeStart::new()).await.unwrap();
    let ended = robot.end_episode(episode.id, true).await.unwrap().unwrap();
    assert_eq!(ended.result, "aborted");
    assert_eq!(
        transport.commands().last().unwrap(),
        &(
            "end_episode".to_string(),
            json!({"result": "aborted", "episode_id": episode.id as f64})
        )
    );
    robot.disconnect().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn end_episode_with_says_how_the_episode_turned_out() {
    let (robot, transport, _) = connected().await;
    for (result, detail) in [
        (EpisodeResult::Success, None),
        (EpisodeResult::Failure, Some("dropped the cube")),
    ] {
        let episode = robot.start_episode(&EpisodeStart::new()).await.unwrap();
        // The episode named is the argument's, whatever the end says.
        let mut end = EpisodeEnd::new().with_result(result).with_episode(99);
        let mut data = json!({"result": result.as_str(), "episode_id": episode.id as f64});
        if let Some(detail) = detail {
            end = end.with_detail(detail);
            data["detail"] = json!(detail);
        }
        let ended = robot.end_episode_with(episode.id, end.clone()).await;
        let ended = ended.unwrap().unwrap();
        assert_eq!(ended.id, episode.id);
        assert_eq!(ended.result, result.as_str());
        assert_eq!(ended.detail.as_deref(), detail);
        assert_eq!(
            transport.commands().last().unwrap(),
            &("end_episode".to_string(), data)
        );
        // It no longer runs: nothing is sent.
        let sent = transport.commands().len();
        assert_eq!(robot.end_episode_with(episode.id, end).await.unwrap(), None);
        assert_eq!(transport.commands().len(), sent);
    }
    robot.disconnect().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn ending_by_id_never_ends_the_episode_another_client_started_meanwhile() {
    let (robot, transport, _) = connected().await;
    let episode = robot.start_episode(&EpisodeStart::new()).await.unwrap();
    // Episode 1 ends and episode 2 starts before the robot hears of either.
    transport.replace_unheard();

    assert_eq!(robot.end_episode(episode.id, true).await.unwrap(), None);
    assert_eq!(
        transport.commands().last().unwrap().1["episode_id"].as_f64(),
        Some(episode.id as f64)
    );
    assert!(
        transport.episodes.lock().unwrap().running,
        "episode 2 still runs"
    );
    robot.disconnect().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn end_episode_returns_the_end_of_its_own_episode_when_others_interleave() {
    let (robot, transport, _) = connected().await;
    let episode = robot.start_episode(&EpisodeStart::new()).await.unwrap();
    // Another client's episode starts and ends before the robot reads the
    // announcements: its end is the newest one waiting.
    transport.others_between.store(true, Ordering::SeqCst);
    let ended = robot.end_episode(episode.id, true).await.unwrap().unwrap();
    assert_eq!((ended.id, ended.result.as_str()), (episode.id, "aborted"));
    robot.disconnect().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn start_episode_returns_its_own_episode_when_others_interleave() {
    let (robot, transport, _) = connected().await;
    // Another client ends the robot's episode and starts the next one before
    // the reply arrives: the newest start announced is not the robot's.
    transport.others_between.store(true, Ordering::SeqCst);
    let episode = robot
        .start_episode(&EpisodeStart::new().with_task("pick"))
        .await
        .unwrap();
    assert_eq!((episode.id, episode.task.as_deref()), (1, Some("pick")));
    robot.disconnect().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn connecting_again_while_connected_is_refused_and_leaves_the_running_episode() {
    let (robot, transport, seen) = connected().await;
    let episode = robot.start_episode(&EpisodeStart::new()).await.unwrap();
    match robot.connect().await {
        Err(RobotError::Core(CoreError::InvalidState(message))) => {
            assert!(message.contains("connect()"), "{message}")
        }
        other => panic!("expected InvalidState, got {other:?}"),
    }
    assert_eq!(robot.running_episode(), Some(episode.id));
    // A chunk of another episode is still dropped, as before the call.
    transport.broadcast(actions(0, episode.id + 1));
    settle(&transport, &seen, 1, episode.id).await;
    assert_eq!(steps(&seen), [(1, Some(episode.id))]);
    let ended = robot.end_episode(episode.id, false).await.unwrap().unwrap();
    assert_eq!(ended.id, episode.id);
    robot.disconnect().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn an_episode_that_already_ended_is_not_ended_again() {
    let (robot, transport, seen) = connected().await;
    let episode = robot.start_episode(&EpisodeStart::new()).await.unwrap();
    transport.end_by_the_model();
    // The robot hears of the end on its actions thread.
    wait_for("the end to be heard", || robot.running_episode().is_none()).await;
    assert_eq!(robot.end_episode(episode.id, true).await.unwrap(), None);
    assert_eq!(transport.commands().len(), 1, "{:?}", transport.commands());

    // Nor is an episode started since in its place.
    let next = robot.start_episode(&EpisodeStart::new()).await.unwrap();
    assert_eq!(robot.end_episode(episode.id, true).await.unwrap(), None);
    assert_eq!(robot.running_episode(), Some(next.id));
    settle(&transport, &seen, 99, next.id).await;
    robot.disconnect().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_chunk_of_an_episode_that_ended_or_of_an_earlier_one_is_dropped() {
    let (robot, transport, seen) = connected().await;
    let first = robot.start_episode(&EpisodeStart::new()).await.unwrap();
    transport.broadcast(actions(0, first.id));
    transport.broadcast(actions(1, first.id));
    wait_for("the first episode's steps", || steps(&seen).len() == 2).await;

    robot.end_episode(first.id, false).await.unwrap().unwrap();
    // A chunk of the ended episode still on its way.
    transport.broadcast(actions(2, first.id));

    let second = robot.start_episode(&EpisodeStart::new()).await.unwrap();
    // One more of the first episode, arriving after the second started.
    transport.broadcast(actions(3, first.id));
    transport.broadcast(actions(4, second.id));
    settle(&transport, &seen, 5, second.id).await;

    assert_eq!(
        steps(&seen),
        [(0, Some(1)), (1, Some(1)), (4, Some(2)), (5, Some(2))]
    );
    robot.disconnect().await;
}

/// The rows [`Robot::execute`] played: the step and the index of each.
fn log_rows(robot: &Robot) -> Arc<Mutex<Vec<(u64, usize)>>> {
    let rows = Arc::new(Mutex::new(Vec::new()));
    let sink = Arc::clone(&rows);
    robot.execute(move |row: ActionRow| sink.lock().unwrap().push((row.step(), row.index)));
    rows
}

/// A chunk of 100 rows 10 ms apart, captured now: it plays for a second.
fn long_chunk(robot: &Robot, step: u64, episode_id: u64) -> Value {
    let mut chunk = actions(step, episode_id);
    chunk["data"]["capture_time_us"] = json!(robot.clock().now_us());
    chunk["data"]["dt_ms"] = json!(10.0);
    chunk["data"]["chunk"] = json!(vec![[step as f64, 0.5]; 100]);
    chunk
}

#[tokio::test(flavor = "multi_thread")]
async fn the_rows_of_an_episode_stop_as_the_robot_starts_another() {
    let (robot, transport, _) = connected().await;
    let rows = log_rows(&robot);
    let first = robot.start_episode(&EpisodeStart::new()).await.unwrap();
    transport.broadcast(long_chunk(&robot, 0, first.id));
    wait_for("the first rows", || rows.lock().unwrap().len() >= 3).await;

    // The end alone leaves the last chunk playing.
    robot.end_episode(first.id, false).await.unwrap().unwrap();
    let at_end = rows.lock().unwrap().len();
    wait_for("rows after the end", || {
        rows.lock().unwrap().len() >= at_end + 3
    })
    .await;

    let second = robot.start_episode(&EpisodeStart::new()).await.unwrap();
    // The row in flight, at most.
    let at_start = rows.lock().unwrap().len();
    tokio::time::sleep(Duration::from_millis(150)).await;
    assert!(rows.lock().unwrap().len() <= at_start + 1);
    assert!(robot.playback_stats().unwrap().cleared > 0);

    // The new episode plays as usual.
    transport.broadcast(long_chunk(&robot, 1, second.id));
    wait_for("the second episode's rows", || {
        rows.lock().unwrap().last().is_some_and(|row| row.0 == 1)
    })
    .await;
    robot.disconnect().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn the_rows_of_an_episode_stop_as_another_client_starts_one() {
    let (robot, transport, _) = connected().await;
    let rows = log_rows(&robot);
    let started = |id: u64| {
        json!({"type": "episode_started", "data": {
            "episode_id": id, "task": null, "seed": null, "metadata": {},
        }})
    };
    transport.broadcast(started(1));
    transport.broadcast(long_chunk(&robot, 0, 1));
    wait_for("the first rows", || rows.lock().unwrap().len() >= 3).await;

    transport.broadcast(ended(1, "aborted"));
    transport.broadcast(started(2));
    wait_for("the rows dropped", || {
        robot.playback_stats().unwrap().cleared > 0
    })
    .await;
    let stopped = rows.lock().unwrap().len();
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(rows.lock().unwrap().len(), stopped);
    robot.disconnect().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn the_chunks_of_an_episode_the_model_started_on_its_own_are_handed_on() {
    let (robot, transport, seen) = connected().await;
    // A model with implicit episodes starts one with its first step, and
    // ends it as the robot leaves; the robot never sent start_episode.
    transport.broadcast(json!({"type": "episode_started", "data": {
        "episode_id": 1, "task": null, "seed": null, "metadata": {},
    }}));
    transport.broadcast(actions(0, 1));
    transport.broadcast(ended(1, "reset"));
    transport.broadcast(actions(1, 1));
    // And a model without episodes names none.
    let mut plain = actions(2, 1);
    plain["data"].as_object_mut().unwrap().remove("episode_id");
    transport.broadcast(plain);
    wait_for("the steps", || steps(&seen).len() == 2).await;
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(steps(&seen), [(0, Some(1)), (2, None)]);
    robot.disconnect().await;
}

/// The robot's actions and episode boundaries, in the order its callbacks
/// heard them: `step N`, `started N` with the scenario its metadata names, or
/// `ended N` with the result.
fn log_policy(robot: &Robot) -> Arc<Mutex<Vec<String>>> {
    let log: Arc<Mutex<Vec<String>>> = Arc::default();
    let sink = Arc::clone(&log);
    robot.on_actions(move |a| sink.lock().unwrap().push(format!("step {}", a.step)));
    let sink = Arc::clone(&log);
    robot.on_episode(move |boundary| {
        let line = match boundary {
            EpisodeMessage::Started(episode) => format!(
                "started {} {}",
                episode.id,
                episode
                    .metadata
                    .get("scenario")
                    .and_then(Value::as_str)
                    .unwrap_or("-")
            ),
            EpisodeMessage::Ended(ended) => format!("ended {} {}", ended.id, ended.result),
        };
        sink.lock().unwrap().push(line);
    });
    log
}

#[tokio::test(flavor = "multi_thread")]
async fn the_robot_hears_an_episode_another_client_starts_and_ends_in_order_with_its_chunks() {
    let (robot, transport, _) = connected().await;
    let log = log_policy(&robot);
    // An operator starts episode 1 for a scenario, the policy steps in it,
    // and the operator ends it.
    transport.broadcast(json!({"type": "episode_started", "data": {
        "episode_id": 1, "task": "pick", "seed": 7, "metadata": {"scenario": "slide"},
    }}));
    transport.broadcast(actions(0, 1));
    transport.broadcast(actions(1, 1));
    transport.broadcast(ended(1, "success"));
    wait_for("the end", || log.lock().unwrap().len() >= 4).await;
    assert_eq!(
        *log.lock().unwrap(),
        ["started 1 slide", "step 0", "step 1", "ended 1 success"]
    );
    robot.disconnect().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn the_robot_hears_the_start_and_end_of_its_own_episode_once() {
    let (robot, transport, _) = connected().await;
    let log = log_policy(&robot);
    let start = EpisodeStart::new()
        .with_metadata(json!({"scenario": "plate"}).as_object().unwrap().clone());
    let episode = robot.start_episode(&start).await.unwrap();
    robot.end_episode(episode.id, true).await.unwrap();
    // Everything sent before the marker of the next episode reached the thread.
    transport.broadcast(json!({"type": "episode_started", "data": {
        "episode_id": 2, "task": null, "seed": null, "metadata": {},
    }}));
    transport.broadcast(actions(9, 2));
    wait_for("the marker", || {
        log.lock().unwrap().last().map(String::as_str) == Some("step 9")
    })
    .await;
    assert_eq!(
        *log.lock().unwrap(),
        [
            "started 1 plate",
            "ended 1 aborted",
            "started 2 -",
            "step 9"
        ]
    );
    robot.disconnect().await;
}
