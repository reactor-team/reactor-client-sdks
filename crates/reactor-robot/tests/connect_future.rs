//! [`Robot::connect`] returns a [`RobotFuture`]: awaited, or blocked on with
//! a timeout, cancelled, and tried again until the session is ready.
//!
//! The runtime is played in-process: [`LocalRuntime`] answers the local HTTP
//! API, refusing to start the session as many times as it is told to first,
//! and [`Transport`] stands in for the peer connection, answering `join` and
//! every publish as a robot policy does.

mod support;

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures::channel::{mpsc, oneshot};
use futures::StreamExt;
use prost::Message as _;
use reactor_core::error::CoreError;
use reactor_core::http::{HttpClient, HttpRequest, HttpResponse, Method, StaticAuth};
use reactor_core::peer::{PeerConnectionState, PeerEvent, PeerTransport, PreparedOffer};
use reactor_core::protocol::session::TrackCapability;
use reactor_core::protocol::webrtc::IceServer;
use reactor_core::protocol::wire::v1::common::MessageKind;
use reactor_core::protocol::wire::v1::control::{
    control_client_message, control_server_message, ControlClientMessage, ControlServerMessage,
};
use reactor_core::protocol::wire::v1::track::PublishTrackResponse;
use reactor_core::reactor::ReactorDeps;
use reactor_core::runtime::Platform;
use reactor_core::state::ReactorStatus;
use reactor_core::{BoxFut, SharedAuth, SharedHttp, SharedPeer, SharedPlatform};
use reactor_robot::{FutureError, Robot, RobotConfig, RobotError, RobotFuture};
use serde_json::json;

const API_URL: &str = "http://localhost:8080";
const MODEL: &str = "robot-echo";

/// How the runtime answers `start_session` before it starts one.
#[derive(Clone, Copy)]
enum Refusal {
    /// Busy for now: a 503 that asks to try again shortly.
    Busy,
    /// A request it will never take: a 400.
    Bad,
}

/// A local runtime's HTTP API and signaling, serving one session with one
/// camera, `scene`.
struct LocalRuntime {
    /// How many `start_session` it refuses before it takes one, and how.
    refuse: Mutex<(usize, Refusal)>,
    starts: AtomicUsize,
    stops: AtomicUsize,
}

impl LocalRuntime {
    fn new(refusals: usize, how: Refusal) -> Arc<Self> {
        Arc::new(Self {
            refuse: Mutex::new((refusals, how)),
            starts: AtomicUsize::new(0),
            stops: AtomicUsize::new(0),
        })
    }

    fn starts(&self) -> usize {
        self.starts.load(Ordering::SeqCst)
    }

    fn stops(&self) -> usize {
        self.stops.load(Ordering::SeqCst)
    }
}

#[reactor_core::async_trait]
impl HttpClient for LocalRuntime {
    async fn request(&self, req: HttpRequest) -> Result<HttpResponse, CoreError> {
        let ok = |body: serde_json::Value| {
            Ok(HttpResponse {
                status: 200,
                headers: vec![],
                body: body.to_string().into_bytes(),
            })
        };
        let path = req.url.strip_prefix(API_URL).unwrap_or(&req.url);
        let transport = "/sessions/sess_1/transport/webrtc";
        match (req.method, path) {
            (Method::Post, "/start_session") => {
                self.starts.fetch_add(1, Ordering::SeqCst);
                let mut refuse = self.refuse.lock().unwrap();
                if refuse.0 > 0 {
                    refuse.0 -= 1;
                    let (status, retry_after_ms) = match refuse.1 {
                        Refusal::Busy => (503, Some(10.0)),
                        Refusal::Bad => (400, None),
                    };
                    return Err(CoreError::Status {
                        status,
                        context: "start session".into(),
                        body: String::new(),
                        retry_after_ms,
                    });
                }
                ok(json!({
                    "session_id": "sess_1",
                    "state": "ACTIVE",
                    "selected_transport": {"protocol": "webrtc", "version": "1.0"},
                    "capabilities": {"protocol_version": "1.0", "tracks": [
                        {"name": "scene", "kind": "video", "direction": "sendonly"},
                    ]},
                }))
            }
            (Method::Post, "/stop_session") => {
                self.stops.fetch_add(1, Ordering::SeqCst);
                ok(json!({}))
            }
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

/// The peer connection to the runtime, answering as a robot policy does.
struct Transport {
    events: mpsc::UnboundedSender<PeerEvent>,
    /// When set, `set_remote_description` says so on it once reached, and
    /// then never returns: an attempt suspended in the middle.
    stall: Mutex<Option<oneshot::Sender<()>>>,
    closes: AtomicUsize,
}

#[reactor_core::async_trait]
impl PeerTransport for Transport {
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
        let stall = self.stall.lock().unwrap().take();
        if let Some(reached) = stall {
            let _ = reached.send(());
            futures::future::pending::<()>().await;
        }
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
        self.closes.fetch_add(1, Ordering::SeqCst);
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
            .map(|d| d.as_secs_f64() * 1000.0)
            .unwrap_or(0.0)
    }
}

/// A robot on `runtime`, with its transport's events fed to it on the
/// current tokio runtime.
fn robot(runtime: &Arc<LocalRuntime>) -> Arc<Robot> {
    robot_on(runtime, None).0
}

/// A robot on `runtime` and its transport, whose first attempt stalls in
/// `set_remote_description` after saying so on `stall`, when given.
fn robot_on(
    runtime: &Arc<LocalRuntime>,
    stall: Option<oneshot::Sender<()>>,
) -> (Arc<Robot>, Arc<Transport>) {
    let (tx, mut rx) = mpsc::unbounded();
    let transport = Arc::new(Transport {
        events: tx,
        stall: Mutex::new(stall),
        closes: AtomicUsize::new(0),
    });
    let deps = ReactorDeps {
        http: runtime.clone() as SharedHttp,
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

/// Blocks on `future` from a thread of its own, as a host outside any async
/// runtime does, with `runtime`'s timers reachable from it.
async fn result_on_a_thread<T: Send + 'static>(
    future: Arc<RobotFuture<T, RobotError>>,
    timeout: Option<Duration>,
) -> Result<T, RobotError> {
    let handle = tokio::runtime::Handle::current();
    tokio::task::spawn_blocking(move || {
        let _entered = handle.enter();
        future.result(timeout)
    })
    .await
    .unwrap()
}

#[tokio::test(flavor = "multi_thread")]
async fn connect_is_awaited() {
    let runtime = LocalRuntime::new(0, Refusal::Busy);
    let robot = robot(&runtime);

    tokio::time::timeout(Duration::from_secs(5), robot.connect())
        .await
        .expect("connect() must not hang")
        .unwrap();

    assert_eq!(robot.reactor().status(), ReactorStatus::Ready);
    assert_eq!(robot.cameras(), ["scene"]);
    robot.disconnect().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn connect_is_blocked_on_with_a_timeout_and_is_done_after() {
    let runtime = LocalRuntime::new(0, Refusal::Busy);
    let robot = robot(&runtime);
    let future = Arc::new(robot.connect());
    assert!(!future.done(), "nothing ran before it was driven");

    result_on_a_thread(Arc::clone(&future), Some(Duration::from_secs(5)))
        .await
        .unwrap();

    assert!(future.done());
    assert!(!future.cancelled());
    assert_eq!(robot.reactor().status(), ReactorStatus::Ready);
    // The outcome is handed out once.
    assert!(matches!(
        future.result(Some(Duration::ZERO)),
        Err(RobotError::Future(FutureError::Taken))
    ));
    robot.disconnect().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn connect_tries_again_until_the_session_is_ready() {
    let runtime = LocalRuntime::new(3, Refusal::Busy);
    let robot = robot(&runtime);

    tokio::time::timeout(Duration::from_secs(5), robot.connect())
        .await
        .expect("connect() must not hang")
        .unwrap();

    assert_eq!(runtime.starts(), 4, "three refusals, then the session");
    assert_eq!(robot.reactor().status(), ReactorStatus::Ready);
    robot.disconnect().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_failure_retrying_would_not_fix_ends_the_connect() {
    let runtime = LocalRuntime::new(1, Refusal::Bad);
    let robot = robot(&runtime);

    let error = tokio::time::timeout(Duration::from_secs(5), robot.connect())
        .await
        .expect("connect() must not hang")
        .unwrap_err();

    assert!(
        matches!(
            error,
            RobotError::Core(CoreError::Status { status: 400, .. })
        ),
        "{error}"
    );
    assert!(!error.recoverable());
    assert_eq!(runtime.starts(), 1);
    assert_eq!(robot.reactor().status(), ReactorStatus::Disconnected);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_wait_that_times_out_leaves_the_connect_running_until_it_is_cancelled() {
    // Busy for ever: the connect never ends on its own.
    let runtime = LocalRuntime::new(usize::MAX, Refusal::Busy);
    let robot = robot(&runtime);
    let future = Arc::new(robot.connect());

    let timed_out = result_on_a_thread(Arc::clone(&future), Some(Duration::from_millis(100))).await;
    assert!(
        matches!(timed_out, Err(RobotError::Future(FutureError::TimedOut(_)))),
        "{timed_out:?}"
    );
    assert!(!future.done());
    let starts = runtime.starts();
    assert!(starts > 1, "it went on trying: {starts} start(s)");

    // Cancelled from here while another thread waits on it.
    let waiting = tokio::spawn(result_on_a_thread(Arc::clone(&future), None));
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(future.cancel(), "it was still running");

    let cancelled = tokio::time::timeout(Duration::from_secs(5), waiting)
        .await
        .expect("a cancel ends the wait")
        .unwrap();
    assert!(
        matches!(cancelled, Err(RobotError::Future(FutureError::Cancelled))),
        "{cancelled:?}"
    );
    assert!(future.done());
    assert!(future.cancelled());
    assert!(!future.cancel(), "nothing left to cancel");
    assert_eq!(robot.reactor().status(), ReactorStatus::Disconnected);

    // Nothing tries again once it is cancelled.
    let starts = runtime.starts();
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(runtime.starts(), starts);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_connect_cancelled_before_it_was_driven_never_starts() {
    let runtime = LocalRuntime::new(0, Refusal::Busy);
    let robot = robot(&runtime);
    let future = robot.connect();

    assert!(future.cancel());
    assert!(future.done());
    assert!(matches!(
        future.await,
        Err(RobotError::Future(FutureError::Cancelled))
    ));
    assert_eq!(runtime.starts(), 0);
    assert_eq!(robot.reactor().status(), ReactorStatus::Disconnected);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_cancelled_robot_connects_again() {
    let runtime = LocalRuntime::new(usize::MAX, Refusal::Busy);
    let robot = robot(&runtime);
    let future = robot.connect();
    let cancel = future.cancel_token();
    let connecting = tokio::spawn(future);
    tokio::time::sleep(Duration::from_millis(50)).await;
    cancel.cancel();
    assert!(matches!(
        connecting.await.unwrap(),
        Err(RobotError::Future(FutureError::Cancelled))
    ));

    runtime.refuse.lock().unwrap().0 = 0;
    tokio::time::timeout(Duration::from_secs(5), robot.connect())
        .await
        .expect("connect() must not hang")
        .unwrap();
    assert_eq!(robot.reactor().status(), ReactorStatus::Ready);
    robot.disconnect().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_cancel_inside_an_attempt_stops_it_there_and_disconnects_what_it_started() {
    let runtime = LocalRuntime::new(0, Refusal::Busy);
    let (reached_tx, reached) = oneshot::channel();
    let (robot, transport) = robot_on(&runtime, Some(reached_tx));
    let future = robot.connect();
    let cancel = future.cancel_token();
    let connecting = tokio::spawn(future);

    // The attempt started the session and is suspended inside the transport.
    tokio::time::timeout(Duration::from_secs(5), reached)
        .await
        .expect("the attempt reaches set_remote_description")
        .unwrap();
    assert_eq!(runtime.starts(), 1);
    assert_eq!(
        (runtime.stops(), transport.closes.load(Ordering::SeqCst)),
        (0, 0)
    );

    cancel.cancel();
    let cancelled = tokio::time::timeout(Duration::from_secs(5), connecting)
        .await
        .expect("a cancel ends a suspended attempt")
        .unwrap();
    assert!(
        matches!(cancelled, Err(RobotError::Future(FutureError::Cancelled))),
        "{cancelled:?}"
    );
    assert_eq!(robot.reactor().status(), ReactorStatus::Disconnected);
    assert_eq!(runtime.stops(), 1, "the session it started is stopped");
    assert!(
        transport.closes.load(Ordering::SeqCst) >= 1,
        "the transport it opened is closed"
    );

    // Nothing tries again once it is cancelled.
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(runtime.starts(), 1);
}
