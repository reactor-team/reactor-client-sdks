//! A [`Robot`] and an [`Operator`] each take their role as they connect, and
//! send only the commands the model's `joined` lists for it.
//!
//! The runtime is played in-process: [`Runtime`] answers the HTTP API and the
//! WebRTC signaling for one session, and each client gets a [`Connection`]
//! that answers the control channel and the data channel as a robot policy
//! does. It answers `join` with the commands [`commands_of`] gives the role,
//! acknowledges every other command, and records what reached it.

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
use reactor_core::reactor::{Reactor, ReactorDeps};
use reactor_core::runtime::Platform;
use reactor_core::state::ReactorStatus;
use reactor_core::{BoxFut, SharedAuth, SharedHttp, SharedPeer, SharedPlatform};
use reactor_robot::{
    CommandError, JoinError, Operator, OperatorConfig, OperatorError, Robot, RobotConfig,
    RobotError, OPERATOR_ROLE, ROBOT_ROLE,
};
use serde_json::{json, Value};

const API_URL: &str = "http://localhost:8080";
const SESSION: &str = "sess_1";

/// The commands the model lets each role send, in its contract's order.
fn commands_of(role: &str) -> Vec<&'static str> {
    match role {
        "robot" => vec!["join", "observe", "clock_offset", "get_robot_status"],
        _ => vec!["join", "get_robot_status", "set_task", "set_policy_enabled"],
    }
}

/// How the model answers `join`.
#[derive(Clone, Copy, PartialEq, Eq)]
enum JoinAnswer {
    /// With `joined` and the role's commands.
    Joined,
    /// With `joined` and no command list, as a model that predates it.
    WithoutCommands,
    /// With `joined` and the role's commands, but `step: false` whatever the
    /// role.
    NoStep,
    /// With `joined` and the role's commands, and `step: true` for this role
    /// alone, whatever its name: a model whose roles are its own.
    StepFor(&'static str),
    /// With an error, as a model that is no robot policy.
    Refused,
}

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
        let session = json!({
            "session_id": SESSION,
            "state": "ACTIVE",
            "selected_transport": {"protocol": "webrtc", "version": "1.0"},
            "capabilities": {"protocol_version": "1.0", "tracks": [
                {"name": "scene", "kind": "video", "direction": "sendonly"},
                {"name": "scene_view", "kind": "video", "direction": "recvonly"},
            ]},
        });
        let path = req.url.strip_prefix(API_URL).unwrap_or(&req.url);
        let transport = format!("/sessions/{SESSION}/transport/webrtc");
        match (req.method, path) {
            (Method::Post, "/start_session") | (Method::Get, "/session") => ok(session),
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

/// One client's peer connection, with the runtime's end of its channels.
struct Connection {
    events: mpsc::UnboundedSender<PeerEvent>,
    answer: JoinAnswer,
    /// Each command that reached the model, by name, in order.
    commands: Mutex<Vec<String>>,
    /// Each camera published, and whether the client had joined by then.
    published: Mutex<Vec<(String, bool)>>,
}

impl Connection {
    fn commands(&self) -> Vec<String> {
        self.commands.lock().unwrap().clone()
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
        self.commands.lock().unwrap().push(command.r#type.clone());
        let data = command.data.map(struct_to_value).unwrap_or(Value::Null);
        let reply = match (command.r#type.as_str(), self.answer) {
            ("join", JoinAnswer::Refused) => data_server_message::Payload::Error(WireError {
                code: "unknown_command".into(),
                message: "no command join".into(),
                ..Default::default()
            }),
            ("join", answer) => {
                let role = data["role"].as_str().unwrap_or_default();
                let step = match answer {
                    JoinAnswer::StepFor(stepping) => role == stepping,
                    JoinAnswer::NoStep => false,
                    _ => role == "robot",
                };
                let mut joined = json!({"role": role, "step": step});
                if answer != JoinAnswer::WithoutCommands {
                    joined["commands"] = json!(commands_of(role));
                }
                data_server_message::Payload::Message(ModelMessage {
                    r#type: "joined".into(),
                    data: value_to_struct(joined),
                })
            }
            ("get_robot_status", _) => data_server_message::Payload::Message(ModelMessage {
                r#type: "robot_status".into(),
                data: value_to_struct(json!({"connections": 2})),
            }),
            _ => {
                self.respond(message.request_id, None);
                return Ok(());
            }
        };
        self.respond(message.request_id, Some(reply));
        Ok(())
    }

    fn send_control(&self, payload: &[u8]) -> Result<(), CoreError> {
        if support::answer_schema(&self.events, payload) {
            return Ok(());
        }
        let message = ControlClientMessage::decode(payload).expect("a control message");
        if let Some(control_client_message::Payload::PublishTrack(publish)) = message.payload {
            let joined = self.commands().iter().any(|c| c == "join");
            self.published
                .lock()
                .unwrap()
                .push((publish.name.clone(), joined));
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

/// A client's connection, and the dependencies of a client on it.
fn host(
    answer: JoinAnswer,
) -> (
    Arc<Connection>,
    ReactorDeps,
    mpsc::UnboundedReceiver<PeerEvent>,
) {
    let (tx, rx) = mpsc::unbounded();
    let connection = Arc::new(Connection {
        events: tx,
        answer,
        commands: Mutex::default(),
        published: Mutex::default(),
    });
    let deps = ReactorDeps {
        http: Arc::new(Runtime) as SharedHttp,
        auth: Arc::new(StaticAuth(None)) as SharedAuth,
        platform: Arc::new(TokioPlatform) as SharedPlatform,
        peer: connection.clone() as SharedPeer,
    };
    (connection, deps, rx)
}

/// Feeds the connection's events to `client`, as a host does.
fn wire(client: &Arc<Reactor>, mut events: mpsc::UnboundedReceiver<PeerEvent>) {
    let client = client.clone();
    tokio::spawn(async move {
        while let Some(event) = events.next().await {
            client.handle_peer_event(event).await;
        }
    });
}

fn robot(answer: JoinAnswer) -> (Arc<Robot>, Arc<Connection>) {
    robot_as(answer, ROBOT_ROLE)
}

/// A robot that joins as `role`.
fn robot_as(answer: JoinAnswer, role: &str) -> (Arc<Robot>, Arc<Connection>) {
    let (connection, deps, events) = host(answer);
    let robot = Arc::new(Robot::new(
        deps,
        RobotConfig::new(API_URL, "robot-echo")
            .with_local(true)
            .with_role(role),
    ));
    wire(robot.reactor(), events);
    (robot, connection)
}

fn operator(answer: JoinAnswer) -> (Operator, Arc<Connection>) {
    operator_as(answer, OPERATOR_ROLE)
}

/// An operator that joins as `role`.
fn operator_as(answer: JoinAnswer, role: &str) -> (Operator, Arc<Connection>) {
    let (connection, deps, events) = host(answer);
    let operator = Operator::new(
        deps,
        OperatorConfig::new(API_URL, SESSION)
            .with_local(true)
            .with_role(role),
    );
    wire(operator.reactor(), events);
    (operator, connection)
}

async fn within<T>(future: impl std::future::Future<Output = T>) -> T {
    tokio::time::timeout(Duration::from_secs(5), future)
        .await
        .expect("must not hang")
}

fn strings(names: &[&str]) -> Vec<String> {
    names.iter().map(|n| n.to_string()).collect()
}

#[tokio::test]
async fn a_robot_joins_as_robot_before_it_publishes_and_sends_only_what_joined_lists() {
    let (robot, connection) = robot(JoinAnswer::Joined);
    within(robot.connect()).await.unwrap();

    let joined = robot.joined().expect("joined once connected");
    assert_eq!(joined.role, ROBOT_ROLE);
    assert!(joined.step);
    assert_eq!(robot.commands(), strings(&commands_of("robot")[1..]));
    // Connecting measures no clock offset: the host runs that after.
    assert_eq!(connection.commands(), ["join"]);
    assert_eq!(
        *connection.published.lock().unwrap(),
        [("scene".to_string(), true)],
        "the camera is published once the robot has joined"
    );

    // A listed command goes out, and its reply comes back.
    let reply = within(robot.send_command("get_robot_status", json!({})))
        .await
        .unwrap();
    assert_eq!(reply.unwrap()["type"], "robot_status");

    // An operator's command is refused before it leaves.
    match within(robot.send_command("set_task", json!({"task": "pick"}))).await {
        Err(CommandError::NotAllowed {
            command,
            role,
            allowed,
        }) => {
            assert_eq!(command, "set_task");
            assert_eq!(role, ROBOT_ROLE);
            assert_eq!(allowed, strings(&commands_of("robot")[1..]));
        }
        other => panic!("expected NotAllowed, got {other:?}"),
    }
    // So is joining again, though join is listed.
    assert!(matches!(
        within(robot.send_command("join", json!({"role": "operator"}))).await,
        Err(CommandError::NotAllowed { .. })
    ));
    assert_eq!(connection.commands(), ["join", "get_robot_status"]);

    robot.disconnect().await;
    assert!(robot.joined().is_none());
    assert!(robot.commands().is_empty());
    assert!(matches!(
        within(robot.send_command("get_robot_status", json!({}))).await,
        Err(CommandError::NotConnected)
    ));
}

#[tokio::test]
async fn an_operator_joins_as_operator_and_sends_only_what_joined_lists() {
    let (operator, connection) = operator(JoinAnswer::Joined);
    assert!(matches!(
        within(operator.send_command("set_task", json!({}))).await,
        Err(CommandError::NotConnected)
    ));
    within(operator.connect()).await.unwrap();

    let joined = operator.joined().expect("joined once connected");
    assert_eq!(joined.role, OPERATOR_ROLE);
    assert!(!joined.step);
    assert_eq!(operator.commands(), strings(&commands_of("operator")[1..]));

    let reply = within(operator.send_command("set_task", json!({"task": "pick"})))
        .await
        .unwrap();
    assert!(reply.is_none());

    // A robot's command, and one the model does not have, never leave.
    for command in ["observe", "clock_offset", "home"] {
        match within(operator.send_command(command, json!({}))).await {
            Err(CommandError::NotAllowed { role, .. }) => assert_eq!(role, OPERATOR_ROLE),
            other => panic!("{command}: expected NotAllowed, got {other:?}"),
        }
    }
    assert_eq!(connection.commands(), ["join", "set_task"]);

    operator.disconnect().await;
    assert!(operator.joined().is_none());
    assert!(operator.commands().is_empty());
}

#[tokio::test]
async fn a_model_that_refuses_join_leaves_the_client_disconnected() {
    let (robot, connection) = robot(JoinAnswer::Refused);
    match within(robot.connect()).await {
        Err(RobotError::Join(JoinError::Core(CoreError::CommandRequest {
            command, code, ..
        }))) => {
            assert_eq!(command, "join");
            assert_eq!(code, "unknown_command");
        }
        other => panic!("expected a refused join, got {other:?}"),
    }
    assert_eq!(robot.reactor().status(), ReactorStatus::Disconnected);
    assert!(robot.joined().is_none());
    assert!(robot.cameras().is_empty());
    assert!(connection.published.lock().unwrap().is_empty());

    let (operator, _) = operator(JoinAnswer::Refused);
    assert!(matches!(
        within(operator.connect()).await,
        Err(OperatorError::Join(JoinError::Core(_)))
    ));
    assert_eq!(operator.reactor().status(), ReactorStatus::Disconnected);
    assert!(operator.joined().is_none());
}

#[tokio::test]
async fn a_joined_without_its_commands_leaves_the_client_disconnected() {
    let (robot, _) = robot(JoinAnswer::WithoutCommands);
    assert!(matches!(
        within(robot.connect()).await,
        Err(RobotError::Join(JoinError::Malformed(_)))
    ));
    assert_eq!(robot.reactor().status(), ReactorStatus::Disconnected);

    let (operator, _) = operator(JoinAnswer::WithoutCommands);
    assert!(matches!(
        within(operator.connect()).await,
        Err(OperatorError::Join(JoinError::Malformed(_)))
    ));
    assert_eq!(operator.reactor().status(), ReactorStatus::Disconnected);
}

#[tokio::test]
async fn a_robot_joined_without_the_right_to_step_publishes_nothing_and_is_disconnected() {
    let (robot, connection) = robot(JoinAnswer::NoStep);
    match within(robot.connect()).await {
        Err(RobotError::Join(JoinError::CannotStep { role })) => assert_eq!(role, ROBOT_ROLE),
        other => panic!("expected CannotStep, got {other:?}"),
    }
    assert_eq!(robot.reactor().status(), ReactorStatus::Disconnected);
    assert!(robot.joined().is_none());
    assert!(connection.published.lock().unwrap().is_empty());

    // An operator never steps: the same answer lets it join.
    let (operator, _) = operator(JoinAnswer::NoStep);
    within(operator.connect()).await.unwrap();
    assert!(!operator.joined().unwrap().step);
    operator.disconnect().await;
}

#[tokio::test]
async fn a_robot_joins_as_a_role_of_its_own_that_steps_the_policy() {
    let (robot, connection) = robot_as(JoinAnswer::StepFor("arm_left"), "arm_left");
    within(robot.connect()).await.unwrap();

    let joined = robot.joined().expect("joined once connected");
    assert_eq!(joined.role, "arm_left");
    assert!(joined.step);
    let sent = connection.commands();
    assert_eq!(sent, ["join"]);
    assert_eq!(
        *connection.published.lock().unwrap(),
        [("scene".to_string(), true)],
        "the camera is published once the robot has joined"
    );
    robot.disconnect().await;
}

#[tokio::test]
async fn an_operator_joins_as_a_role_of_its_own_that_does_not_step_the_policy() {
    let (operator, _) = operator_as(JoinAnswer::Joined, "viewer");
    within(operator.connect()).await.unwrap();

    let joined = operator.joined().expect("joined once connected");
    assert_eq!(joined.role, "viewer");
    assert!(!joined.step);
    operator.disconnect().await;
}

#[tokio::test]
async fn a_robot_whose_role_of_its_own_may_not_step_is_refused_and_names_the_role() {
    // The model lets only "robot" step, so "arm_left" may not.
    let (robot, connection) = robot_as(JoinAnswer::Joined, "arm_left");
    let error = within(robot.connect()).await.unwrap_err();
    match &error {
        RobotError::Join(JoinError::CannotStep { role }) => assert_eq!(role, "arm_left"),
        other => panic!("expected CannotStep, got {other:?}"),
    }
    assert!(error.to_string().contains("\"arm_left\""), "{error}");
    assert_eq!(robot.reactor().status(), ReactorStatus::Disconnected);
    assert!(robot.joined().is_none());
    assert!(connection.published.lock().unwrap().is_empty());
}

#[tokio::test]
async fn an_operator_whose_role_steps_the_policy_is_refused_and_names_the_role() {
    // A role of its own the model lets step.
    let (custom, _) = operator_as(JoinAnswer::StepFor("arm_left"), "arm_left");
    let error = within(custom.connect()).await.unwrap_err();
    match &error {
        OperatorError::Join(JoinError::MustNotStep { role }) => assert_eq!(role, "arm_left"),
        other => panic!("expected MustNotStep, got {other:?}"),
    }
    assert!(error.to_string().contains("\"arm_left\""), "{error}");
    assert_eq!(custom.reactor().status(), ReactorStatus::Disconnected);
    assert!(custom.joined().is_none());

    // The check is on `step`, not on the name: "operator" that steps is
    // refused too.
    let (operator, _) = operator(JoinAnswer::StepFor(OPERATOR_ROLE));
    assert!(matches!(
        within(operator.connect()).await,
        Err(OperatorError::Join(JoinError::MustNotStep { role })) if role == OPERATOR_ROLE
    ));
    assert_eq!(operator.reactor().status(), ReactorStatus::Disconnected);
}

#[tokio::test]
async fn a_robot_with_an_empty_role_is_refused_before_it_connects() {
    let (robot, connection) = robot_as(JoinAnswer::Joined, "");
    let error = within(robot.connect()).await.unwrap_err();
    assert!(
        matches!(error, RobotError::Join(JoinError::EmptyRole)),
        "expected EmptyRole, got {error:?}"
    );
    // Refused for good: connect does not retry it.
    assert!(!error.recoverable());
    assert_eq!(robot.reactor().status(), ReactorStatus::Disconnected);
    assert!(robot.joined().is_none());
    assert!(
        connection.commands().is_empty(),
        "no join reaches the model"
    );
    assert!(connection.published.lock().unwrap().is_empty());
}

#[tokio::test]
async fn an_operator_with_an_empty_role_is_refused_before_it_connects() {
    let (operator, connection) = operator_as(JoinAnswer::Joined, "");
    let error = within(operator.connect()).await.unwrap_err();
    assert!(
        matches!(error, OperatorError::Join(JoinError::EmptyRole)),
        "expected EmptyRole, got {error:?}"
    );
    assert_eq!(operator.reactor().status(), ReactorStatus::Disconnected);
    assert!(operator.joined().is_none());
    assert!(
        connection.commands().is_empty(),
        "no join reaches the model"
    );
}

/// Ends the client's transport, as a network that drops does, and waits until
/// its session is no longer ready.
async fn lose_transport(client: &Reactor, connection: &Connection) {
    connection
        .events
        .unbounded_send(PeerEvent::ConnectionStateChanged(
            PeerConnectionState::Failed,
        ))
        .unwrap();
    within(async {
        while client.status() == ReactorStatus::Ready {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await;
}

#[tokio::test]
async fn a_lost_transport_forgets_the_role_of_a_robot_and_of_an_operator() {
    let (robot, connection) = robot(JoinAnswer::Joined);
    within(robot.connect()).await.unwrap();
    assert!(!robot.commands().is_empty());
    lose_transport(robot.reactor(), &connection).await;

    assert!(robot.joined().is_none());
    assert!(robot.commands().is_empty());
    assert!(matches!(
        within(robot.send_command("get_robot_status", json!({}))).await,
        Err(CommandError::NotConnected)
    ));

    let (operator, connection) = operator(JoinAnswer::Joined);
    within(operator.connect()).await.unwrap();
    assert!(!operator.commands().is_empty());
    lose_transport(operator.reactor(), &connection).await;

    assert!(operator.joined().is_none());
    assert!(operator.commands().is_empty());
    assert!(matches!(
        within(operator.send_command("set_task", json!({}))).await,
        Err(CommandError::NotConnected)
    ));
    // Nothing reached the model after the loss.
    assert_eq!(connection.commands(), ["join"]);
}

#[tokio::test]
async fn connecting_a_robot_already_connected_fails_and_keeps_its_role() {
    let (robot, _) = robot(JoinAnswer::Joined);
    within(robot.connect()).await.unwrap();

    assert!(within(robot.connect()).await.is_err());
    assert_eq!(robot.joined().map(|j| j.role), Some(ROBOT_ROLE.to_string()));
    assert_eq!(robot.commands(), strings(&commands_of("robot")[1..]));
    robot.disconnect().await;
}
