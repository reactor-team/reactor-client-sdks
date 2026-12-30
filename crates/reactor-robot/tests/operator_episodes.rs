//! An [`Operator`] following, starting and ending the episodes of the session
//! a [`Robot`] started: each boundary reaches `on_episode` in order with the
//! actions, and the end an operator declares reaches the robot.
//!
//! The runtime is played in-process: [`LocalRuntime`] answers the local HTTP
//! API and the WebRTC signaling for one session, and each client gets a
//! [`Connection`] that stands in for its peer connection. The connections
//! share one [`Model`], which answers the data channel as a robot policy with
//! explicit episodes does: it announces each boundary to every client before
//! it replies to the command.

// Only its `reply` is used: this model's `joined` lists the episode commands
// for both roles.
#[allow(dead_code)]
mod support;

use std::num::NonZeroUsize;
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
    Actions, CommandError, EpisodeEnd, EpisodeError, EpisodeMessage, EpisodeResult, EpisodeStart,
    JoinedActions, Operator, OperatorConfig, Pulled, Robot, RobotConfig,
};
use serde_json::{json, Value};

const API_URL: &str = "http://localhost:8080";
const SESSION: &str = "sess_1";

fn session() -> Value {
    json!({
        "session_id": SESSION,
        "state": "ACTIVE",
        "selected_transport": {"protocol": "webrtc", "version": "1.0"},
        "capabilities": {"protocol_version": "1.0", "tracks": [
            {"name": "scene", "kind": "video", "direction": "sendonly"},
        ]},
    })
}

/// A local runtime's HTTP API and signaling, serving one session.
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
            (Method::Post, "/start_session") => ok(session()),
            (Method::Get, "/session") => ok(session()),
            (Method::Get, p) if p == format!("/sessions/{SESSION}") => ok(session()),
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

/// The model of the session, shared by every connection.
#[derive(Default)]
struct Model {
    /// Every connection's events, to broadcast to.
    clients: Mutex<Vec<mpsc::UnboundedSender<PeerEvent>>>,
    /// How many episodes started; the newest one's id.
    started: Mutex<u64>,
    running: Mutex<bool>,
    /// Every episode command sent, with its data.
    commands: Mutex<Vec<(String, Value)>>,
}

fn server(request_id: &str, payload: Option<data_server_message::Payload>) -> PeerEvent {
    PeerEvent::DataChannelMessage(
        DataServerMessage {
            request_id: request_id.into(),
            kind: if request_id.is_empty() {
                MessageKind::Notification
            } else {
                MessageKind::Response
            } as i32,
            payload,
        }
        .encode_to_vec(),
    )
}

impl Model {
    /// Sends `message` from the model to every connection.
    fn broadcast(&self, message: Value) {
        let payload = data_server_message::Payload::Message(ModelMessage {
            r#type: message["type"].as_str().unwrap().into(),
            data: value_to_struct(message["data"].clone()),
        });
        for client in self.clients.lock().unwrap().iter() {
            let _ = client.unbounded_send(server("", Some(payload.clone())));
        }
    }

    fn commands(&self) -> Vec<(String, Value)> {
        self.commands.lock().unwrap().clone()
    }

    /// Answers the command `kind` with `data`, request `id`, from `client`.
    fn command(
        &self,
        client: &mpsc::UnboundedSender<PeerEvent>,
        id: &str,
        kind: &str,
        data: Value,
    ) {
        let refuse = |code: &str| {
            let _ = client.unbounded_send(server(
                id,
                Some(data_server_message::Payload::Error(WireError {
                    code: code.into(),
                    message: format!("refused: {code}"),
                    ..Default::default()
                })),
            ));
        };
        let acknowledge = || {
            let _ = client.unbounded_send(server(id, None));
        };
        match kind {
            "join" => support::reply(
                client,
                id,
                "joined",
                json!({
                    "role": data["role"],
                    "step": data["role"] == "robot",
                    "commands": ["join", "observe", "start_episode", "end_episode"],
                }),
            ),
            "start_episode" => {
                self.commands
                    .lock()
                    .unwrap()
                    .push((kind.into(), data.clone()));
                let mut running = self.running.lock().unwrap();
                if *running {
                    return refuse("episode_running");
                }
                *running = true;
                let mut started = self.started.lock().unwrap();
                *started += 1;
                let episode = json!({
                    "episode_id": *started,
                    "task": data.get("task").cloned().unwrap_or(Value::Null),
                    "seed": data.get("seed").cloned().unwrap_or(Value::Null),
                    "metadata": data.get("metadata").cloned().unwrap_or(json!({})),
                });
                // Announced to every client, and the sender's reply.
                self.broadcast(json!({"type": "episode_started", "data": episode.clone()}));
                support::reply(client, id, "episode_started", episode);
            }
            "end_episode" => {
                self.commands
                    .lock()
                    .unwrap()
                    .push((kind.into(), data.clone()));
                let result = data.get("result").cloned().unwrap_or(json!("aborted"));
                if !["success", "failure", "aborted"].contains(&result.as_str().unwrap_or("")) {
                    return refuse("invalid_episode");
                }
                let mut running = self.running.lock().unwrap();
                if !*running {
                    return refuse("no_episode");
                }
                // An end that names an episode ends that one only; its id
                // arrives as a JSON number, 7.0.
                let current = *self.started.lock().unwrap();
                if data
                    .get("episode_id")
                    .is_some_and(|id| id.as_f64() != Some(current as f64))
                {
                    return refuse("no_episode");
                }
                *running = false;
                self.broadcast(json!({"type": "episode_ended", "data": {
                    "episode_id": *self.started.lock().unwrap(),
                    "result": result,
                    "reason": if result == json!("success") { Value::Null } else { json!("end_episode") },
                    "detail": data.get("detail").cloned().unwrap_or(Value::Null),
                    "steps": 2,
                    "duration_ms": 80.0,
                }}));
                acknowledge();
            }
            _ => acknowledge(),
        }
    }
}

/// One client's peer connection to the runtime.
struct Connection {
    events: mpsc::UnboundedSender<PeerEvent>,
    model: Arc<Model>,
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
        if let Some(data_client_message::Payload::Command(command)) = message.payload {
            let data = command.data.map(struct_to_value).unwrap_or(Value::Null);
            self.model
                .command(&self.events, &message.request_id, &command.r#type, data);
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

/// The dependencies of a client on a new connection to `model`, and that
/// connection's events, to feed to the client.
fn connection(
    model: &Arc<Model>,
) -> (
    reactor_core::reactor::ReactorDeps,
    mpsc::UnboundedReceiver<PeerEvent>,
) {
    let (tx, rx) = mpsc::unbounded();
    model.clients.lock().unwrap().push(tx.clone());
    let deps = reactor_core::reactor::ReactorDeps {
        http: Arc::new(LocalRuntime) as SharedHttp,
        auth: Arc::new(StaticAuth(None)) as SharedAuth,
        platform: Arc::new(TokioPlatform) as SharedPlatform,
        peer: Arc::new(Connection {
            events: tx,
            model: Arc::clone(model),
        }) as SharedPeer,
    };
    (deps, rx)
}

fn wire(
    client: &Arc<reactor_core::reactor::Reactor>,
    mut events: mpsc::UnboundedReceiver<PeerEvent>,
) {
    let client = client.clone();
    tokio::spawn(async move {
        while let Some(event) = events.next().await {
            client.handle_peer_event(event).await;
        }
    });
}

/// What an operator's callbacks saw, in the order they saw it.
#[derive(Debug, Clone, PartialEq)]
enum Seen {
    Started(u64),
    Actions(u64, Option<u64>),
    Ended(u64, String),
}

/// A robot and an operator connected to the session, with what reaches the
/// robot's actions callback and the operator's callbacks.
async fn connected() -> (
    Arc<Model>,
    Arc<Robot>,
    Operator,
    Arc<Mutex<Vec<Actions>>>,
    Arc<Mutex<Vec<Seen>>>,
) {
    let model = Arc::new(Model::default());
    let (deps, events) = connection(&model);
    let robot = Arc::new(Robot::new(
        deps,
        RobotConfig::new(API_URL, "robot-echo").with_local(true),
    ));
    wire(robot.reactor(), events);
    let robot_seen = Arc::new(Mutex::new(Vec::new()));
    let sink = Arc::clone(&robot_seen);
    robot.on_actions(move |a| sink.lock().unwrap().push(a));
    tokio::time::timeout(Duration::from_secs(5), robot.connect())
        .await
        .expect("connect() must not hang")
        .unwrap();

    let (deps, events) = connection(&model);
    let operator = Operator::new(deps, OperatorConfig::new(API_URL, SESSION).with_local(true));
    wire(operator.reactor(), events);
    let seen = Arc::new(Mutex::new(Vec::new()));
    let sink = Arc::clone(&seen);
    operator.on_actions(move |a: JoinedActions| {
        sink.lock()
            .unwrap()
            .push(Seen::Actions(a.actions.step, a.actions.episode_id))
    });
    let sink = Arc::clone(&seen);
    operator.on_episode(move |boundary| {
        sink.lock().unwrap().push(match boundary {
            EpisodeMessage::Started(episode) => Seen::Started(episode.id),
            EpisodeMessage::Ended(ended) => Seen::Ended(ended.id, ended.result),
        })
    });
    tokio::time::timeout(Duration::from_secs(5), operator.connect())
        .await
        .expect("connect() must not hang")
        .unwrap();
    (model, robot, operator, robot_seen, seen)
}

fn actions(step: u64, episode_id: u64) -> Value {
    json!({"type": "actions", "data": {
        "step": step,
        "capture_time_us": 1_000_000 + step * 33_000,
        "episode_id": episode_id,
        "episode_step": step,
        "chunk": [[step as f64, 0.5]],
        "dt_ms": 20.0,
        "names": null,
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
async fn an_operator_ends_the_episode_with_its_result_and_the_robot_sees_the_end() {
    let (model, robot, operator, robot_seen, seen) = connected().await;
    let episode = operator
        .start_episode(&EpisodeStart::new().with_task("pick the cube"))
        .await
        .unwrap();
    assert_eq!(
        (episode.id, episode.task.as_deref()),
        (1, Some("pick the cube"))
    );
    assert_eq!(operator.running_episode(), Some(1));
    wait_for("the robot to hear the start", || {
        robot.running_episode() == Some(1)
    })
    .await;

    model.broadcast(actions(0, 1));
    model.broadcast(actions(1, 1));
    wait_for("the robot's actions", || {
        robot_seen.lock().unwrap().len() == 2
    })
    .await;

    let ended = operator
        .end_episode(
            &EpisodeEnd::new()
                .with_result(EpisodeResult::Success)
                .with_detail("cube in the bin"),
        )
        .await
        .unwrap()
        .expect("an episode ran");
    assert_eq!(ended.id, 1);
    assert_eq!(ended.result, "success");
    assert_eq!(ended.reason, None, "a success has no reason");
    assert_eq!(ended.detail.as_deref(), Some("cube in the bin"));
    assert_eq!(
        model.commands().last().unwrap(),
        &(
            "end_episode".to_string(),
            json!({"result": "success", "detail": "cube in the bin"})
        )
    );
    assert_eq!(operator.running_episode(), None);

    // The robot hears the end, and hands on no chunk of the episode after it.
    wait_for("the robot to hear the end", || {
        robot.running_episode().is_none()
    })
    .await;
    let result = robot.run_episode(1, None).await.unwrap();
    assert_eq!((result.result.as_str(), result.steps), ("success", 2));
    model.broadcast(actions(2, 1));

    // The operator's callbacks saw the boundaries and the actions in order.
    wait_for("the operator's end", || seen.lock().unwrap().len() == 5).await;
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(
        *seen.lock().unwrap(),
        [
            Seen::Started(1),
            Seen::Actions(0, Some(1)),
            Seen::Actions(1, Some(1)),
            Seen::Ended(1, "success".into()),
            Seen::Actions(2, Some(1)),
        ]
    );
    assert_eq!(robot_seen.lock().unwrap().len(), 2);
    operator.disconnect().await;
    robot.disconnect().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn an_operator_ends_whichever_episode_runs_and_none_when_none_does() {
    let (model, robot, operator, _, _) = connected().await;
    assert_eq!(
        operator.end_episode(&EpisodeEnd::new()).await.unwrap(),
        None
    );

    // The robot started this one; the operator never ends one in its name,
    // but it ends whichever runs, with nothing declared as aborted.
    robot.start_episode(&EpisodeStart::new()).await.unwrap();
    let ended = operator
        .end_episode(&EpisodeEnd::new())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(ended.result, "aborted");
    assert_eq!(model.commands().last().unwrap().1, json!({}));

    operator.start_episode(&EpisodeStart::new()).await.unwrap();
    match operator.start_episode(&EpisodeStart::new()).await {
        Err(EpisodeError::Command(CommandError::Core(CoreError::CommandRequest {
            code, ..
        }))) => assert_eq!(code, "episode_running"),
        other => panic!("expected episode_running, got {other:?}"),
    }
    operator.disconnect().await;
    robot.disconnect().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn an_operator_ending_another_episode_than_the_one_running_ends_none() {
    let (model, robot, operator, _, seen) = connected().await;
    operator.start_episode(&EpisodeStart::new()).await.unwrap();
    wait_for("the operator's start", || seen.lock().unwrap().len() == 1).await;

    // Episode 1 runs; an end that names episode 7 is refused by the model,
    // as the operator keeps no running id of its own to check it against.
    assert_eq!(
        operator
            .end_episode(&EpisodeEnd::new().with_episode(7))
            .await
            .unwrap(),
        None
    );
    assert_eq!(
        model.commands().last().unwrap(),
        &("end_episode".to_string(), json!({"episode_id": 7.0}))
    );
    assert_eq!(operator.running_episode(), Some(1));
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(*seen.lock().unwrap(), [Seen::Started(1)]);

    // Named right, it ends.
    let ended = operator
        .end_episode(&EpisodeEnd::new().with_episode(1))
        .await
        .unwrap()
        .expect("episode 1 ran");
    assert_eq!(ended.id, 1);
    operator.disconnect().await;
    robot.disconnect().await;
}

/// Takes the next item of a stream or an episode, waiting for it on a
/// blocking thread: it arrives on the operator's actions thread.
async fn pulled<T: Send + 'static>(
    take: impl FnOnce(Option<Duration>) -> Pulled<T> + Send + 'static,
) -> Pulled<T> {
    tokio::task::spawn_blocking(move || take(Some(Duration::from_secs(5))))
        .await
        .unwrap()
}

#[tokio::test(flavor = "multi_thread")]
async fn episodes_hands_over_each_episode_with_its_actions_and_ends_when_the_operator_drops() {
    let (model, robot, operator, _, seen) = connected().await;
    // An episode that runs when the stream is made: the stream never hands it
    // over, nor its actions.
    robot.start_episode(&EpisodeStart::new()).await.unwrap();
    model.broadcast(actions(0, 1));
    wait_for("the operator to hear episode 1", || {
        seen.lock().unwrap().len() == 2
    })
    .await;
    let stream = Arc::new(operator.episodes(NonZeroUsize::new(8).unwrap()));
    model.broadcast(actions(1, 1));
    operator.end_episode(&EpisodeEnd::new()).await.unwrap();
    // Made between two episodes: it hears the next start as the first does.
    let late = Arc::new(operator.episodes(NonZeroUsize::new(8).unwrap()));

    robot
        .start_episode(&EpisodeStart::new().with_task("pick the cube"))
        .await
        .unwrap();
    model.broadcast(actions(2, 2));
    model.broadcast(actions(3, 2));
    operator
        .end_episode(&EpisodeEnd::new().with_result(EpisodeResult::Success))
        .await
        .unwrap();
    model.broadcast(actions(4, 2)); // after its end: left out
    operator.start_episode(&EpisodeStart::new()).await.unwrap();
    model.broadcast(actions(5, 3));

    let s = Arc::clone(&stream);
    let Pulled::Item(first) = pulled(move |t| s.next(t)).await else {
        panic!("episode 1 is left out, 2 is handed over");
    };
    assert_eq!(first.episode().id, 2);
    assert_eq!(first.episode().task.as_deref(), Some("pick the cube"));
    let mut steps = Vec::new();
    loop {
        let e = first.clone();
        match pulled(move |t| e.next(t)).await {
            Pulled::Item(a) => steps.push(a.actions.step),
            Pulled::Ended => break,
            Pulled::Pending => panic!("episode 2 ended"),
        }
    }
    assert_eq!(steps, [2, 3]);
    assert_eq!(first.ended().map(|e| e.result).as_deref(), Some("success"));

    let s = Arc::clone(&stream);
    let Pulled::Item(second) = pulled(move |t| s.next(t)).await else {
        panic!("episode 3 is handed over");
    };
    assert_eq!(second.episode().id, 3);
    let e = second.clone();
    assert_eq!(
        pulled(move |t| e.next(t)).await.map(|a| a.actions.step),
        Pulled::Item(5)
    );
    assert_eq!(
        second.next(Some(Duration::ZERO)).map(|_| ()),
        Pulled::Pending
    );
    let l = Arc::clone(&late);
    let Pulled::Item(heard_late) = pulled(move |t| l.next(t)).await else {
        panic!("the late stream hands over episode 2");
    };
    assert_eq!(heard_late.episode().id, 2);

    // Dropping the operator closes episode 3 with no end, and ends the stream.
    drop(operator);
    let e = second.clone();
    assert_eq!(pulled(move |t| e.next(t)).await.map(|_| ()), Pulled::Ended);
    assert_eq!(second.ended(), None);
    let s = Arc::clone(&stream);
    assert_eq!(pulled(move |t| s.next(t)).await.map(|_| ()), Pulled::Ended);
    robot.disconnect().await;
}
