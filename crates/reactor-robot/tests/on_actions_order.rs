//! A connected [`Robot`] handing the policy's actions to its callback: one
//! SDK thread, in the order the messages arrived, one call at a time.
//!
//! The runtime is played in-process: [`LocalRuntime`] answers the local HTTP
//! API and the WebRTC signaling, and [`PolicyTransport`] stands in for the
//! peer connection, answering the control channel as the runtime does. The
//! test plays the model's side of the data channel, sending `actions` and
//! `actions_failed` as the runtime broadcasts them.

mod support;

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, ThreadId};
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
use reactor_core::protocol::wire::v1::control::{
    control_client_message, control_server_message, ControlClientMessage, ControlServerMessage,
};
use reactor_core::protocol::wire::v1::data::{data_server_message, DataServerMessage};
use reactor_core::protocol::wire::v1::model::ModelMessage;
use reactor_core::protocol::wire::v1::track::PublishTrackResponse;
use reactor_core::runtime::Platform;
use reactor_core::{BoxFut, SharedAuth, SharedHttp, SharedPeer, SharedPlatform};
use reactor_robot::{Actions, Robot, RobotConfig};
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

fn actions(step: u64) -> Value {
    json!({"type": "actions", "data": {
        "step": step,
        "capture_time_us": 1_000_000 + step * 33_000,
        "chunk": [[step as f64, 0.5], [step as f64 + 0.25, 0.75]],
        "dt_ms": 20.0,
        "names": ["j0", "j1"],
        "extra": {},
        "generate_ms": 4.0,
        "observation_age_ms": 6.0,
    }})
}

/// What the callback saw.
#[derive(Default)]
struct Calls {
    actions: Mutex<Vec<Actions>>,
    threads: Mutex<Vec<ThreadId>>,
    /// Calls running right now, and the most that ever ran at once.
    running: AtomicUsize,
    most_at_once: AtomicUsize,
}

impl Calls {
    fn record(&self, actions: Actions, work: Duration) {
        let running = self.running.fetch_add(1, Ordering::SeqCst) + 1;
        self.most_at_once.fetch_max(running, Ordering::SeqCst);
        self.threads.lock().unwrap().push(thread::current().id());
        thread::sleep(work);
        self.actions.lock().unwrap().push(actions);
        self.running.fetch_sub(1, Ordering::SeqCst);
    }

    fn steps(&self) -> Vec<u64> {
        self.actions
            .lock()
            .unwrap()
            .iter()
            .map(|a| a.step)
            .collect()
    }
}

async fn wait_for(what: &str, done: impl Fn() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(5);
    while !done() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        tokio::time::sleep(Duration::from_millis(2)).await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn actions_reach_the_callback_in_order_on_one_sdk_thread_one_call_at_a_time() {
    let (robot, transport) = connected().await;
    let calls = Arc::new(Calls::default());
    let seen = Arc::clone(&calls);
    // A callback slower than the messages arrive, so they pile up behind it.
    robot.on_actions(move |a| seen.record(a, Duration::from_millis(2)));

    let steps = 60;
    for step in 0..steps {
        transport.broadcast(actions(step));
    }
    wait_for("every step", || calls.steps().len() == steps as usize).await;

    assert_eq!(calls.steps(), (0..steps).collect::<Vec<_>>());
    assert_eq!(calls.most_at_once.load(Ordering::SeqCst), 1);
    let threads = calls.threads.lock().unwrap().clone();
    assert!(threads.iter().all(|t| *t == threads[0]), "{threads:?}");
    assert_ne!(threads[0], thread::current().id());

    // The callback gets the message typed, stamps exact.
    let second = calls.actions.lock().unwrap()[1].clone();
    assert_eq!(second.capture_time_us, 1_033_000);
    assert_eq!(second.chunk.shape(), (2, 2));
    assert_eq!(second.chunk.row(1), Some(&[1.25, 0.75][..]));
    robot.disconnect().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn failed_steps_malformed_actions_and_other_messages_never_reach_the_callback() {
    let (robot, transport) = connected().await;
    let calls = Arc::new(Calls::default());
    let seen = Arc::clone(&calls);
    robot.on_actions(move |a| seen.record(a, Duration::ZERO));

    transport.broadcast(actions(0));
    transport.broadcast(json!({"type": "actions_failed", "data": {
        "step": 1, "capture_time_us": 1_033_000, "reason": "RuntimeError: boom",
    }}));
    let mut ragged = actions(2);
    ragged["data"]["chunk"] = json!([[1.0, 2.0], [3.0]]);
    transport.broadcast(ragged);
    transport.broadcast(json!({"type": "joined", "data": {"role": "robot"}}));
    transport.broadcast(actions(3));
    wait_for("the valid steps", || calls.steps().len() == 2).await;
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(calls.steps(), [0, 3]);
    robot.disconnect().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_new_callback_replaces_the_old_one_even_from_inside_it() {
    let (robot, transport) = connected().await;
    let robot = Arc::new(robot);
    let calls = Arc::new(Calls::default());
    let replaced = Arc::new(AtomicBool::new(false));
    let (seen, again, flag) = (Arc::clone(&calls), Arc::downgrade(&robot), replaced.clone());
    robot.on_actions(move |_| {
        // Setting a callback from inside one does not wait on itself.
        if let Some(robot) = again.upgrade() {
            let seen = Arc::clone(&seen);
            robot.on_actions(move |a| seen.record(a, Duration::ZERO));
        }
        flag.store(true, Ordering::SeqCst);
    });

    transport.broadcast(actions(0));
    wait_for("the first callback", || replaced.load(Ordering::SeqCst)).await;
    transport.broadcast(actions(1));
    wait_for("the second callback", || calls.steps().len() == 1).await;
    assert_eq!(calls.steps(), [1]);
    robot.disconnect().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn execute_plays_the_rows_of_each_chunk_the_callback_gets_on_another_thread() {
    let (robot, transport) = connected().await;
    let rows = Arc::new(Mutex::new(Vec::new()));
    let (played, player_thread) = (Arc::clone(&rows), Arc::new(Mutex::new(None)));
    let thread_of_player = Arc::clone(&player_thread);
    robot.execute(move |row| {
        *thread_of_player.lock().unwrap() = Some(thread::current().id());
        played
            .lock()
            .unwrap()
            .push((row.step(), row.index, row.values().to_vec()));
    });
    let calls = Arc::new(Calls::default());
    let seen = Arc::clone(&calls);
    robot.on_actions(move |a| seen.record(a, Duration::ZERO));
    assert_eq!(robot.playback_stats().map(|s| s.chunks), Some(0));

    // Captured now on the robot's clock: row 0 is due at once, row 1 in 20 ms.
    let mut message = actions(4);
    message["data"]["capture_time_us"] = json!(robot.clock().now_us());
    transport.broadcast(message);
    wait_for("the chunk's rows", || {
        let stats = robot.playback_stats().unwrap();
        stats.played + stats.late == 2
    })
    .await;
    wait_for("the callback", || calls.steps() == [4]).await;

    let rows = rows.lock().unwrap().clone();
    assert!(!rows.is_empty());
    assert!(rows.iter().all(|(step, _, _)| *step == 4), "{rows:?}");
    if let Some((_, index, values)) = rows.iter().find(|(_, index, _)| *index == 1) {
        assert_eq!((*index, values.as_slice()), (1, &[4.25, 0.75][..]));
    }
    let player = player_thread.lock().unwrap().unwrap();
    assert_ne!(player, calls.threads.lock().unwrap()[0]);
    assert_ne!(player, thread::current().id());

    // Step 4 played: an older step is ignored.
    transport.broadcast(actions(3));
    wait_for("the older step to reach on_actions", || {
        calls.steps() == [4, 3]
    })
    .await;
    assert_eq!(robot.playback_stats().unwrap().stale, 1);
    robot.disconnect().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_chunk_still_queued_at_disconnect_is_never_played() {
    let (robot, transport) = connected().await;
    let rows = Arc::new(Mutex::new(Vec::new()));
    let played = Arc::clone(&rows);
    robot.execute(move |row| played.lock().unwrap().push((row.step(), row.index)));
    // on_actions holds the actions thread on step 1, with step 2 queued
    // behind it, while the robot disconnects.
    let (entered_tx, entered) = std::sync::mpsc::channel();
    let (release, released) = std::sync::mpsc::channel::<()>();
    let released = Mutex::new(released);
    let calls = Arc::new(Calls::default());
    let seen = Arc::clone(&calls);
    robot.on_actions(move |a| {
        if a.step == 1 {
            entered_tx.send(()).unwrap();
            released.lock().unwrap().recv().unwrap();
        }
        seen.record(a, Duration::ZERO);
    });
    for step in [1, 2] {
        let mut message = actions(step);
        message["data"]["capture_time_us"] = json!(robot.clock().now_us());
        transport.broadcast(message);
    }
    tokio::task::spawn_blocking(move || entered.recv_timeout(Duration::from_secs(5)))
        .await
        .unwrap()
        .expect("on_actions must get step 1");

    robot.disconnect().await;
    release.send(()).unwrap();
    wait_for("step 1 to leave on_actions", || {
        calls.steps().first() == Some(&1)
    })
    .await;
    tokio::time::sleep(Duration::from_millis(60)).await;

    // Step 2 reached the robot before the loss when it was dispatched before
    // it: nothing hands it on then. When the transport dispatched it only
    // after, on_actions may still get it. Either way, the player was closed
    // at the disconnect and never gets it.
    let steps = calls.steps();
    assert!(steps == [1] || steps == [1, 2], "{steps:?}");
    assert_eq!(robot.playback_stats().unwrap().chunks, 1);
    let rows = rows.lock().unwrap().clone();
    assert!(rows.iter().all(|(step, _)| *step == 1), "{rows:?}");
}
