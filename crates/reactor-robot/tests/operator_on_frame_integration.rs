//! An [`Operator`] watching a camera's view gets each frame with the stamp of
//! the capture it shows, and nothing of what it does not watch; and gets each
//! step's actions joined to the frames of the capture the step observed.
//!
//! The runtime is played in-process: [`Runtime`] answers the HTTP API and the
//! WebRTC signaling for one session, and [`Connection`] stands in for the
//! operator's peer connection. Like the runtime, it starts every output paused
//! and sends media on an output only once the operator resumes it. The test
//! plays the model: it emits the robot's frames on each camera's view, each
//! with its capture stamp in its frame metadata, as the runtime does, and
//! sends its `actions`.

mod support;

use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant};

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
use reactor_core::protocol::wire::v1::control::{control_client_message, ControlClientMessage};
use reactor_core::protocol::wire::v1::data::{data_server_message, DataServerMessage};
use reactor_core::protocol::wire::v1::model::ModelMessage;
use reactor_core::reactor::{Reactor, ReactorDeps};
use reactor_core::runtime::Platform;
use reactor_core::{BoxFut, SharedAuth, SharedHttp, SharedPeer, SharedPlatform};
use reactor_robot::{JoinedActions, Operator, OperatorConfig};
use serde_json::{json, Value};

const API_URL: &str = "http://localhost:8080";
const SESSION: &str = "sess_1";

/// The model's tracks: two cameras in, each shown on its view, plus a picture
/// out.
fn tracks() -> Value {
    json!([
        {"name": "scene", "kind": "video", "direction": "sendonly"},
        {"name": "wrist", "kind": "video", "direction": "sendonly"},
        {"name": "main_video", "kind": "video", "direction": "recvonly"},
        {"name": "scene_view", "kind": "video", "direction": "recvonly"},
        {"name": "wrist_view", "kind": "video", "direction": "recvonly"},
    ])
}

/// The session, run in `generation` as the runtime reports it: `None`, as a
/// runtime from before the mode existed, for streamed.
fn session(generation: Option<&str>) -> Value {
    let mut session = json!({
        "session_id": SESSION,
        "state": "ACTIVE",
        "selected_transport": {"protocol": "webrtc", "version": "1.0"},
        "capabilities": {"protocol_version": "1.0", "tracks": tracks()},
    });
    if let Some(generation) = generation {
        session["generation"] = json!(generation);
    }
    session
}

/// A local runtime's HTTP API and signaling, serving one running session in
/// the generation mode it reports.
struct Runtime {
    generation: Option<&'static str>,
}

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
        let transport = format!("/sessions/{SESSION}/transport/webrtc");
        match (req.method, path) {
            (Method::Get, "/session") => ok(session(self.generation)),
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

/// The operator's peer connection to the runtime.
struct Connection {
    events: mpsc::UnboundedSender<PeerEvent>,
    /// The outputs the runtime sends media on, once resumed.
    sending: Mutex<Vec<String>>,
    /// Outputs whose resume, or pause, the control channel refuses.
    fail_resume: Mutex<Vec<String>>,
    fail_pause: Mutex<Vec<String>>,
    /// Whether its data channel negotiated chunking.
    chunked: bool,
}

impl Connection {
    fn sends(&self, output: &str) -> bool {
        self.sending.lock().unwrap().iter().any(|o| o == output)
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
        self.events
            .unbounded_send(PeerEvent::DataChannelMessage(encoded))
            .unwrap();
    }
}

#[reactor_core::async_trait]
impl PeerTransport for Connection {
    /// Messages travel whole in-process; a test may still say the channel
    /// did not negotiate chunking, as an older transport does.
    fn data_channel_chunked(&self) -> bool {
        self.chunked
    }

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
        let message = ControlClientMessage::decode(payload).expect("a control message");
        match message.payload {
            Some(control_client_message::Payload::ResumeTrack(resume))
                if self.fail_resume.lock().unwrap().contains(&resume.name) =>
            {
                return Err(CoreError::Peer(format!(
                    "refused to resume {}",
                    resume.name
                )));
            }
            Some(control_client_message::Payload::PauseTrack(pause))
                if self.fail_pause.lock().unwrap().contains(&pause.name) =>
            {
                return Err(CoreError::Peer(format!("refused to pause {}", pause.name)));
            }
            Some(control_client_message::Payload::ResumeTrack(resume)) => {
                let mut sending = self.sending.lock().unwrap();
                if !sending.contains(&resume.name) {
                    sending.push(resume.name.clone());
                    let _ = self.events.unbounded_send(PeerEvent::TrackReceived {
                        name: Some(resume.name),
                        mid: None,
                    });
                }
            }
            Some(control_client_message::Payload::PauseTrack(pause)) => {
                self.sending.lock().unwrap().retain(|n| *n != pause.name);
            }
            _ => {}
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

/// What the operator's callback received: the track and the stamp of each
/// frame, in the order it was called.
type Received = Arc<Mutex<Vec<(String, Option<i64>)>>>;

/// An operator joined to the running session, with its callback set.
async fn joined() -> (Operator, Arc<Connection>, Received) {
    joined_to(None).await
}

/// An operator joined to a session the runtime reports as run in
/// `generation`, with its callback set.
async fn joined_to(generation: Option<&'static str>) -> (Operator, Arc<Connection>, Received) {
    joined_over(generation, true).await
}

/// [`joined_to`], over a data channel that negotiated chunking or not.
async fn joined_over(
    generation: Option<&'static str>,
    chunked: bool,
) -> (Operator, Arc<Connection>, Received) {
    let (tx, mut rx) = mpsc::unbounded();
    let connection = Arc::new(Connection {
        events: tx,
        sending: Mutex::default(),
        fail_resume: Mutex::default(),
        fail_pause: Mutex::default(),
        chunked,
    });
    let deps = ReactorDeps {
        http: Arc::new(Runtime { generation }) as SharedHttp,
        auth: Arc::new(StaticAuth(None)) as SharedAuth,
        platform: Arc::new(TokioPlatform) as SharedPlatform,
        peer: connection.clone() as SharedPeer,
    };
    let operator = Operator::new(deps, OperatorConfig::new(API_URL, SESSION).with_local(true));
    let client: Weak<Reactor> = Arc::downgrade(operator.reactor());
    tokio::spawn(async move {
        while let Some(event) = rx.next().await {
            let Some(client) = client.upgrade() else {
                break;
            };
            client.handle_peer_event(event).await;
        }
    });
    let received: Received = Arc::default();
    let sink = received.clone();
    operator.on_frame(move |track, frame| {
        assert_eq!(*frame.data, [7; 12], "the pixels pass through untouched");
        sink.lock()
            .unwrap()
            .push((track.to_string(), frame.capture_time_us));
    });
    tokio::time::timeout(Duration::from_secs(5), operator.connect())
        .await
        .expect("connect() must not hang")
        .unwrap();
    (operator, connection, received)
}

/// The model's side: the frames on their way to the operator.
#[derive(Default)]
struct Model {
    /// Frames emitted on a view the operator watches and not delivered yet,
    /// oldest first.
    in_flight: Vec<(&'static str, i64)>,
}

/// The metadata the model sends with a view frame stamped `stamp`.
fn stamped(stamp: i64) -> Vec<u8> {
    json!({"capture_time_us": stamp}).to_string().into_bytes()
}

impl Model {
    /// Emits a frame of `camera`, stamped `stamp`, on its view.
    fn emit(&mut self, connection: &Connection, camera: &'static str, stamp: i64) {
        if connection.sends(&format!("{camera}_view")) {
            self.in_flight.push((camera, stamp));
        }
    }

    /// Delivers the oldest `count` frames in flight to the operator, each with
    /// its stamp in its metadata. Returns their stamps.
    fn arrive(&mut self, operator: &Operator, count: usize) -> Vec<i64> {
        self.in_flight
            .drain(..count)
            .map(|(camera, stamp)| {
                operator.receive_frame(
                    &format!("{camera}_view"),
                    2,
                    2,
                    vec![7; 12],
                    &stamped(stamp),
                );
                stamp
            })
            .collect()
    }

    /// Loses the oldest `count` frames in flight on their way.
    fn lose(&mut self, count: usize) {
        self.in_flight.drain(..count);
    }

    fn actions(&self, step: u64, capture_time_us: i64) -> Value {
        json!({"type": "actions", "data": {
            "step": step,
            "capture_time_us": capture_time_us,
            "chunk": [[0.0]],
            "dt_ms": 20.0,
            "names": null,
            "generate_ms": 1.0,
            "observation_age_ms": 2.0,
        }})
    }
}

/// Long enough for a message to reach the operator.
async fn settle() {
    tokio::time::sleep(Duration::from_millis(50)).await;
}

/// Waits until the callback received `count` frames, or fails.
async fn wait_for(received: &Received, count: usize) -> Vec<(String, Option<i64>)> {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let now = received.lock().unwrap().clone();
        if now.len() >= count {
            return now;
        }
        assert!(
            Instant::now() < deadline,
            "got {} of {count} frames",
            now.len()
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

/// Stamp of the `n`-th frame of a camera, 30 frames a second.
fn stamp(camera_base: i64, n: i64) -> i64 {
    camera_base + n * 33_333
}

#[tokio::test(flavor = "multi_thread")]
async fn frames_of_a_watched_view_arrive_with_their_stamps_and_unwatched_tracks_deliver_nothing() {
    let (operator, connection, received) = joined().await;
    let mut model = Model::default();

    // The session ran a while before the operator watched anything.
    for n in 0..100 {
        model.emit(&connection, "scene", stamp(1_000_000, n));
        model.emit(&connection, "wrist", stamp(2_000_000, n));
    }
    assert!(model.in_flight.is_empty());

    let watched = operator.watch(["scene", "main_video"]).await.unwrap();
    assert_eq!(watched, ["main_video", "scene_view"]);

    let mut arrived = Vec::new();
    let mut other_output = 0;
    for step in 0..20 {
        // Three frames of each camera per step, every one stamped.
        let first = 100 + 3 * step;
        for n in first..first + 3 {
            model.emit(&connection, "scene", stamp(1_000_000, n));
            model.emit(&connection, "wrist", stamp(2_000_000, n));
        }
        let in_flight = model.in_flight.len();
        arrived.extend(model.arrive(&operator, in_flight));
        operator.receive_frame("main_video", 2, 2, vec![7; 12], &[]);
        other_output += 1;
        // Each step's frames reach the callback before the next step's: all
        // of them at once would be more than the delivery queue holds, and a
        // full queue drops its oldest frame.
        wait_for(&received, arrived.len() + other_output).await;
    }

    let got = wait_for(&received, arrived.len() + other_output).await;
    let scene: Vec<Option<i64>> = got
        .iter()
        .filter(|(track, _)| track == "scene")
        .map(|(_, stamp)| *stamp)
        .collect();
    // Every frame received, each with the stamp of the frame the model
    // emitted, in order: increasing.
    assert_eq!(scene, arrived.iter().copied().map(Some).collect::<Vec<_>>());
    assert!(arrived.windows(2).all(|w| w[0] < w[1]));
    // Another output by its own name, with no stamp.
    let main_video: Vec<&Option<i64>> = got
        .iter()
        .filter(|(track, _)| track == "main_video")
        .map(|(_, stamp)| stamp)
        .collect();
    assert_eq!(main_video.len(), other_output);
    assert!(main_video.iter().all(|s| s.is_none()));
    // The wrist is not watched: nothing of it, even a stray frame.
    operator.receive_frame("wrist_view", 2, 2, vec![7; 12], &stamped(9));
    settle().await;
    let got = received.lock().unwrap().clone();
    assert!(got
        .iter()
        .all(|(track, _)| track == "scene" || track == "main_video"));
    assert_eq!(got.len(), arrived.len() + other_output);

    operator.disconnect().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_view_that_is_no_longer_watched_delivers_nothing_and_the_new_one_its_stamps() {
    let (operator, connection, received) = joined().await;
    let mut model = Model::default();

    operator.watch(["scene"]).await.unwrap();
    for n in 0..4 {
        model.emit(&connection, "scene", stamp(1_000_000, n));
    }
    model.arrive(&operator, 4);
    assert_eq!(wait_for(&received, 4).await.len(), 4);

    // Swapping the scene for the wrist: frames of the scene's view still on
    // their way are dropped.
    operator.watch(["wrist"]).await.unwrap();
    operator.receive_frame("scene_view", 2, 2, vec![7; 12], &stamped(9));
    for n in 0..3 {
        model.emit(&connection, "scene", stamp(1_000_000, 4 + n));
        model.emit(&connection, "wrist", stamp(2_000_000, n));
    }
    let wrist = model.arrive(&operator, 3);

    let got = wait_for(&received, 7).await;
    assert_eq!(
        got[4..],
        wrist
            .iter()
            .map(|s| ("wrist".to_string(), Some(*s)))
            .collect::<Vec<_>>()
    );
    settle().await;
    assert_eq!(received.lock().unwrap().len(), 7);

    operator.disconnect().await;
}

/// The tracks of frames that reached the callback, in order.
fn tracks_received(received: &Received) -> Vec<String> {
    received
        .lock()
        .unwrap()
        .iter()
        .map(|(track, _)| track.clone())
        .collect()
}

#[tokio::test(flavor = "multi_thread")]
async fn a_pause_that_fails_keeps_delivering_the_output_still_watched() {
    let (operator, connection, received) = joined().await;
    operator.watch(["main_video"]).await.unwrap();
    connection
        .fail_pause
        .lock()
        .unwrap()
        .push("main_video".into());

    // Pausing main_video fails first, so nothing else is resumed.
    assert!(operator.watch(["scene"]).await.is_err());
    assert_eq!(operator.watched().await, ["main_video"]);

    // What watched() lists is what is delivered: main_video, not the view.
    operator.receive_frame("main_video", 2, 2, vec![7; 12], &[]);
    operator.receive_frame("scene_view", 2, 2, vec![7; 12], &stamped(9));
    wait_for(&received, 1).await;
    settle().await;
    assert_eq!(tracks_received(&received), ["main_video"]);

    operator.disconnect().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_resume_that_fails_delivers_nothing_of_the_output_it_could_not_resume() {
    let (operator, connection, received) = joined().await;
    operator.watch(["scene"]).await.unwrap();
    connection
        .fail_resume
        .lock()
        .unwrap()
        .push("main_video".into());

    // scene_view stays resumed; main_video is refused.
    assert!(operator.watch(["main_video", "scene"]).await.is_err());
    assert_eq!(operator.watched().await, ["scene_view"]);

    // What watched() lists is what is delivered: the view that stayed
    // resumed, and nothing of main_video, which was asked for but never
    // resumed.
    operator.receive_frame("main_video", 2, 2, vec![7; 12], &[]);
    operator.receive_frame("scene_view", 2, 2, vec![7; 12], &stamped(9));
    wait_for(&received, 1).await;
    settle().await;
    assert_eq!(tracks_received(&received), ["scene"]);

    operator.disconnect().await;
}

/// What the operator's actions callback received, in the order it was called.
type Joined = Arc<Mutex<Vec<JoinedActions>>>;

fn on_actions(operator: &Operator) -> Joined {
    let joined: Joined = Arc::default();
    let sink = joined.clone();
    operator.on_actions(move |actions| sink.lock().unwrap().push(actions));
    joined
}

/// Waits until the actions callback received `count` actions, or fails.
async fn wait_for_actions(joined: &Joined, count: usize) -> Vec<JoinedActions> {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let now = joined.lock().unwrap().clone();
        if now.len() >= count {
            return now;
        }
        assert!(
            Instant::now() < deadline,
            "got {} of {count} actions",
            now.len()
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn actions_are_joined_to_the_frames_of_their_capture_and_name_the_cameras_missing() {
    let (operator, connection, _) = joined().await;
    let joined = on_actions(&operator);
    let mut model = Model::default();
    operator.watch(["scene", "wrist"]).await.unwrap();

    // One capture stamps both cameras alike. Step 4's capture has no wrist
    // frame: it never reaches the operator.
    let mut observed = Vec::new();
    for step in 0..8 {
        let first = 3 * step;
        for n in first..first + 3 {
            model.emit(&connection, "scene", stamp(1_000_000, n));
            if step != 4 {
                model.emit(&connection, "wrist", stamp(1_000_000, n));
            }
        }
        let in_flight = model.in_flight.len();
        model.arrive(&operator, in_flight);
        observed.push(stamp(1_000_000, first + 1));
        connection.broadcast(model.actions(step as u64, observed[step as usize]));
        settle().await;
    }

    // Three seconds of captures later, an actions on the first capture: its
    // frames are too old to be held any more.
    for n in 24..24 + 90 {
        model.emit(&connection, "scene", stamp(1_000_000, n));
        model.emit(&connection, "wrist", stamp(1_000_000, n));
        if n % 15 == 0 {
            let in_flight = model.in_flight.len();
            model.arrive(&operator, in_flight);
        }
    }
    let in_flight = model.in_flight.len();
    model.arrive(&operator, in_flight);
    settle().await;
    connection.broadcast(model.actions(8, observed[0]));

    let got = wait_for_actions(&joined, 9).await;
    // In the order the model sent them.
    let steps: Vec<u64> = got.iter().map(|a| a.actions.step).collect();
    assert_eq!(steps, (0..9).collect::<Vec<_>>());
    for (step, actions) in got[..8].iter().enumerate() {
        let cameras: Vec<&str> = actions.frames.keys().map(String::as_str).collect();
        if step == 4 {
            assert_eq!(cameras, ["scene"], "step {step}");
            assert_eq!(actions.missing, ["wrist"], "step {step}");
        } else {
            assert_eq!(cameras, ["scene", "wrist"], "step {step}");
            assert!(actions.missing.is_empty(), "step {step}");
        }
        for frame in actions.frames.values() {
            assert_eq!(frame.capture_time_us, Some(observed[step]), "step {step}");
            assert_eq!(*frame.data, [7; 12]);
        }
    }
    assert!(got[8].frames.is_empty());
    assert_eq!(got[8].missing, ["scene", "wrist"]);

    operator.disconnect().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn actions_with_nothing_watched_join_nothing_and_miss_nothing() {
    let (operator, connection, _) = joined().await;
    let joined = on_actions(&operator);
    let mut model = Model::default();
    model.emit(&connection, "scene", stamp(1_000_000, 0));
    connection.broadcast(model.actions(0, stamp(1_000_000, 0)));

    let got = wait_for_actions(&joined, 1).await;
    assert!(got[0].frames.is_empty());
    assert!(got[0].missing.is_empty());
    assert_eq!(got[0].actions.capture_time_us, stamp(1_000_000, 0));

    operator.disconnect().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_frame_keeps_its_own_stamp_whatever_frames_were_lost_before_it() {
    let (operator, connection, received) = joined().await;
    let mut model = Model::default();
    operator.watch(["scene"]).await.unwrap();

    for n in 0..6 {
        model.emit(&connection, "scene", stamp(1_000_000, n));
    }
    let mut arrived = model.arrive(&operator, 2);
    model.lose(2);
    arrived.extend(model.arrive(&operator, 2));

    let got = wait_for(&received, 4).await;
    assert_eq!(
        got,
        arrived
            .iter()
            .map(|s| ("scene".to_string(), Some(*s)))
            .collect::<Vec<_>>()
    );
    assert_eq!(
        arrived,
        [
            stamp(1_000_000, 0),
            stamp(1_000_000, 1),
            stamp(1_000_000, 4),
            stamp(1_000_000, 5)
        ]
    );

    operator.disconnect().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_view_frame_with_no_stamp_in_its_metadata_arrives_without_one() {
    let (operator, _connection, received) = joined().await;
    operator.watch(["scene"]).await.unwrap();

    for metadata in [
        &b""[..],
        b"not json",
        br#"{"capture_time_us": "soon"}"#,
        br#"{"seq": 3}"#,
    ] {
        operator.receive_frame("scene_view", 2, 2, vec![7; 12], metadata);
    }
    operator.receive_frame("scene_view", 2, 2, vec![7; 12], &stamped(5_000));

    let got = wait_for(&received, 5).await;
    let stamps: Vec<Option<i64>> = got.iter().map(|(_, stamp)| *stamp).collect();
    assert_eq!(stamps, [None, None, None, None, Some(5_000)]);

    operator.disconnect().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_session_that_starts_over_joins_none_of_the_frames_of_the_one_before() {
    let (operator, connection, _) = joined().await;
    let joined = on_actions(&operator);
    let mut model = Model::default();
    operator.watch(["scene"]).await.unwrap();
    for n in 0..3 {
        model.emit(&connection, "scene", stamp(1_000_000, n));
    }
    model.arrive(&operator, 3);
    connection.broadcast(model.actions(0, stamp(1_000_000, 1)));
    let got = wait_for_actions(&joined, 1).await;
    assert_eq!(got[0].frames.keys().collect::<Vec<_>>(), ["scene"]);

    // The model starts over, and its clock with it: its first step observes
    // a capture stamped as one of the session before, whose frame it never
    // emitted.
    let mut model = Model::default();
    model.emit(&connection, "scene", stamp(1_000_000, 5));
    connection.broadcast(model.actions(0, stamp(1_000_000, 1)));

    let got = wait_for_actions(&joined, 2).await;
    assert!(got[1].frames.is_empty(), "{:?}", got[1].frames.keys());
    assert_eq!(got[1].missing, ["scene"]);

    operator.disconnect().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn an_operator_joins_a_stepped_session_and_watches_a_view_with_its_stamps() {
    watches_a_stepped_session_over(true).await;
}

/// An operator sends no step and receives no step result, only the
/// broadcast actions, so it observes a stepped session over a data channel
/// that did not negotiate chunking.
#[tokio::test(flavor = "multi_thread")]
async fn an_operator_watches_a_stepped_session_over_an_unchunked_data_channel() {
    watches_a_stepped_session_over(false).await;
}

async fn watches_a_stepped_session_over(chunked: bool) {
    let (operator, connection, received) = joined_over(Some("stepped"), chunked).await;
    let mut model = Model::default();
    operator.watch(["scene"]).await.unwrap();

    for n in 0..3 {
        model.emit(&connection, "scene", stamp(1_000_000, n));
    }
    model.arrive(&operator, 3);
    connection.broadcast(model.actions(0, stamp(1_000_000, 2)));

    let got = wait_for(&received, 3).await;
    let stamps: Vec<Option<i64>> = got.iter().map(|(_, s)| *s).collect();
    assert_eq!(
        stamps,
        (0..3)
            .map(|n| Some(stamp(1_000_000, n)))
            .collect::<Vec<_>>()
    );
    operator.disconnect().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn an_operator_refuses_a_session_in_a_mode_it_does_not_know() {
    let (tx, _rx) = mpsc::unbounded();
    let connection = Arc::new(Connection {
        events: tx,
        sending: Mutex::default(),
        fail_resume: Mutex::default(),
        fail_pause: Mutex::default(),
        chunked: true,
    });
    let deps = ReactorDeps {
        http: Arc::new(Runtime {
            generation: Some("batched"),
        }) as SharedHttp,
        auth: Arc::new(StaticAuth(None)) as SharedAuth,
        platform: Arc::new(TokioPlatform) as SharedPlatform,
        peer: connection as SharedPeer,
    };
    let operator = Operator::new(deps, OperatorConfig::new(API_URL, SESSION).with_local(true));
    let result = tokio::time::timeout(Duration::from_secs(5), operator.connect())
        .await
        .expect("connect() must not hang");
    assert!(
        matches!(
            result,
            Err(reactor_robot::OperatorError::Core(
                CoreError::UnsupportedSessionGeneration { .. }
            ))
        ),
        "{result:?}"
    );
    let Err(reactor_robot::OperatorError::Core(error)) = result else {
        unreachable!()
    };
    assert_eq!(
        error.code(),
        reactor_core::error::codes::GENERATION_MODE_MISMATCH
    );
    let message = error.to_string();
    assert!(message.contains("batched"), "{message}");
    assert!(
        !message.contains("streamed"),
        "the operator requested no mode: {message}"
    );
}
