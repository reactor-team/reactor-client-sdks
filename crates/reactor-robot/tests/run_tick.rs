//! The managed loop: a tick at a fixed rate that never drifts, one stamp per
//! tick for every frame and the state, and readers asked in parallel, each
//! within half a period, a slow one left out without a thread piling up.
//!
//! Most tests run the loop on its own, handing each capture to a recording
//! sink. The last one runs it on a [`Robot`] connected to an in-process
//! runtime, as `start` does, and checks what reaches the transport.

mod support;

use std::collections::HashSet;
use std::ops::ControlFlow;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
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
use reactor_core::protocol::wire::v1::common::MessageKind;
use reactor_core::protocol::wire::v1::control::{
    control_client_message, control_server_message, ControlClientMessage, ControlServerMessage,
};
use reactor_core::protocol::wire::v1::data::{data_client_message, DataClientMessage};
use reactor_core::protocol::wire::v1::track::PublishTrackResponse;
use reactor_core::runtime::Platform;
use reactor_core::{BoxFut, SharedAuth, SharedHttp, SharedPeer, SharedPlatform};
use reactor_robot::run;
use reactor_robot::{
    CameraFrame, Capture, Clock, ReaderId, Readers, Robot, RobotConfig, RunError, RunHandle,
};
use serde_json::{json, Value};

/// A 2x2 RGB8 frame.
fn frame() -> CameraFrame {
    CameraFrame::rgb8(2, 2, vec![7; 12])
}

/// Starts a run of `readers` at `hz` that records each capture, with the
/// instant it was handed over.
fn recorded(readers: &Readers, hz: f64) -> (RunHandle, Arc<Mutex<Vec<Capture>>>) {
    let captures = Arc::new(Mutex::new(Vec::new()));
    let sink = Arc::clone(&captures);
    let handle = run::start(readers, hz, Clock::new(), move |capture| {
        sink.lock().unwrap().push(capture);
        ControlFlow::Continue(true)
    })
    .unwrap();
    (handle, captures)
}

/// Waits until `count` captures were recorded, then stops the run.
fn collect(handle: &RunHandle, captures: &Mutex<Vec<Capture>>, count: usize) -> Vec<Capture> {
    let deadline = Instant::now() + Duration::from_secs(20);
    while captures.lock().unwrap().len() < count {
        assert!(Instant::now() < deadline, "the run must keep ticking");
        thread::sleep(Duration::from_millis(5));
    }
    handle.stop();
    handle.wait();
    let mut captures = captures.lock().unwrap();
    captures.truncate(count);
    std::mem::take(&mut *captures)
}

/// How far each capture's stamp is from the grid the first one starts:
/// `(tick index, distance in µs)`.
fn grid(captures: &[Capture], period_us: i64) -> Vec<(i64, i64)> {
    let first = captures[0].capture_time_us();
    captures
        .iter()
        .map(|c| {
            let since = c.capture_time_us() - first;
            let tick = (since + period_us / 2) / period_us;
            (tick, (since - tick * period_us).abs())
        })
        .collect()
}

#[test]
fn ticks_never_drift_however_long_each_tick_takes() {
    // 50 Hz: a tick every 20 ms. The state takes 0 to 6 ms to read; a timer
    // that waited a period after each tick would fall 3 ms behind a tick.
    let reads = Arc::new(AtomicUsize::new(0));
    let mut readers = Readers::new();
    let counter = Arc::clone(&reads);
    readers.state(move || {
        let n = counter.fetch_add(1, Ordering::Relaxed);
        thread::sleep(Duration::from_millis((n % 4 * 2) as u64));
        Some(json!({"n": n}))
    });
    let (handle, captures) = recorded(&readers, 50.0);
    let captures = collect(&handle, &captures, 50);

    let on_grid = grid(&captures, 20_000);
    for (index, (tick, off)) in on_grid.iter().enumerate() {
        assert!(*off < 5_000, "capture {index} is {off} µs off the grid");
        if index > 0 {
            assert!(*tick > on_grid[index - 1].0, "one capture per tick");
        }
    }
    // Over a second of ticks, the last is where the grid puts it.
    let (last_tick, _) = on_grid[on_grid.len() - 1];
    let missed = handle.stats().missed_ticks;
    assert!(
        (49..=49 + missed).contains(&(last_tick as u64)),
        "tick {last_tick}"
    );
}

#[test]
fn every_frame_and_the_state_of_a_tick_carry_its_one_stamp() {
    // 25 Hz: half a period is 20 ms. Each reader takes 8 ms, so all three
    // make it only when they read in parallel.
    let mut readers = Readers::new();
    for camera in ["scene", "wrist"] {
        readers.camera(camera, || {
            thread::sleep(Duration::from_millis(8));
            Some(frame())
        });
    }
    readers.state(|| {
        thread::sleep(Duration::from_millis(8));
        Some(json!({"q": [0.1, 0.2]}))
    });
    let (handle, captures) = recorded(&readers, 25.0);
    let captures = collect(&handle, &captures, 10);

    let mut last = -1;
    for capture in &captures {
        let stamp = capture.capture_time_us();
        assert!(stamp > last, "each tick has a stamp of its own");
        last = stamp;
        let mut tracks: Vec<_> = capture.frames().iter().map(|f| f.track.as_str()).collect();
        tracks.sort_unstable();
        assert_eq!(tracks, ["scene", "wrist"]);
        assert!(capture.frames().iter().all(|f| f.capture_time_us == stamp));
        assert_eq!(capture.captured_state(), Some(&json!({"q": [0.1, 0.2]})));
    }
    let stats = handle.stats();
    assert!(stats.readers.iter().all(|r| r.late == 0 && r.busy == 0));
}

#[test]
fn a_slow_reader_is_left_out_without_piling_up_threads() {
    // 50 Hz, half a period is 10 ms; the wrist takes 70 ms to read.
    let in_flight = Arc::new(AtomicUsize::new(0));
    let most = Arc::new(AtomicUsize::new(0));
    let threads = Arc::new(Mutex::new(HashSet::new()));
    let mut readers = Readers::new();
    readers.camera("scene", || Some(frame()));
    {
        let (in_flight, most, threads) = (in_flight.clone(), most.clone(), threads.clone());
        readers.camera("wrist", move || {
            let now = in_flight.fetch_add(1, Ordering::SeqCst) + 1;
            most.fetch_max(now, Ordering::SeqCst);
            threads.lock().unwrap().insert(thread::current().id());
            thread::sleep(Duration::from_millis(70));
            in_flight.fetch_sub(1, Ordering::SeqCst);
            Some(frame())
        });
    }
    let (handle, captures) = recorded(&readers, 50.0);
    let captures = collect(&handle, &captures, 30);

    // The scene reaches every tick; the wrist never in time.
    for capture in &captures {
        let tracks: Vec<_> = capture.frames().iter().map(|f| f.track.as_str()).collect();
        assert_eq!(tracks, ["scene"]);
    }
    // One read of the wrist at a time, all on one thread.
    assert_eq!(most.load(Ordering::SeqCst), 1);
    assert_eq!(threads.lock().unwrap().len(), 1);

    let stats = handle.stats();
    let wrist = stats
        .readers
        .iter()
        .find(|r| r.reader == ReaderId::Camera("wrist".into()))
        .unwrap();
    assert_eq!(wrist.read, 0);
    assert!(wrist.late > 0, "{wrist:?}");
    assert!(wrist.busy > wrist.late, "asked only while idle: {wrist:?}");
    let scene = &stats.readers[0];
    assert_eq!(scene.late + scene.busy, 0, "{scene:?}");
}

#[test]
fn stop_ends_the_run_within_a_tick_even_with_a_reader_stuck() {
    let mut readers = Readers::new();
    readers.state(|| {
        thread::sleep(Duration::from_secs(2));
        Some(json!({}))
    });
    let (handle, _) = recorded(&readers, 10.0);
    thread::sleep(Duration::from_millis(150));
    let stopping = Instant::now();
    handle.stop();
    let stats = handle.wait();
    assert!(stopping.elapsed() < Duration::from_millis(200));
    assert!(handle.stopped());
    assert!(stats.ticks >= 1);
    let ticks = stats.ticks;
    thread::sleep(Duration::from_millis(150));
    assert_eq!(handle.stats().ticks, ticks, "no tick after stop");
}

/// A sink that holds its first send until released: returns the sink, what
/// tells that the send began, and what releases it.
fn held_sink() -> (
    impl FnMut(Capture) -> ControlFlow<(), bool> + Send + 'static,
    std::sync::mpsc::Receiver<()>,
    std::sync::mpsc::Sender<()>,
) {
    let (entered_tx, entered) = std::sync::mpsc::channel();
    let (release, released) = std::sync::mpsc::channel::<()>();
    let sink = move |_| {
        let _ = entered_tx.send(());
        let _ = released.recv();
        ControlFlow::Continue(true)
    };
    (sink, entered, release)
}

#[test]
fn a_run_asked_to_stop_is_finished_only_once_its_last_tick_ends() {
    let mut readers = Readers::new();
    readers.state(|| Some(json!({})));
    let (sink, entered, release) = held_sink();
    let handle = run::start(&readers, 100.0, Clock::new(), sink).unwrap();
    entered.recv_timeout(Duration::from_secs(5)).unwrap();

    handle.stop();
    assert!(handle.stopped());
    assert!(!handle.finished(), "the last tick is still sending");

    release.send(()).unwrap();
    let stats = handle.wait();
    assert!(handle.finished());
    assert_eq!(stats.sent, 1);
}

#[test]
fn every_handle_waiting_on_a_run_blocks_until_it_ends_and_gets_the_final_stats() {
    let mut readers = Readers::new();
    readers.state(|| Some(json!({})));
    let (sink, entered, release) = held_sink();
    let handle = run::start(&readers, 100.0, Clock::new(), sink).unwrap();
    entered.recv_timeout(Duration::from_secs(5)).unwrap();
    handle.stop();

    let (done, waited) = std::sync::mpsc::channel();
    for waiter in [handle.clone(), handle.clone()] {
        let done = done.clone();
        thread::spawn(move || done.send(waiter.wait()).unwrap());
    }
    assert!(
        waited.recv_timeout(Duration::from_millis(150)).is_err(),
        "no waiter returns while the last tick is held"
    );

    release.send(()).unwrap();
    let first = waited.recv_timeout(Duration::from_secs(5)).unwrap();
    let second = waited.recv_timeout(Duration::from_secs(5)).unwrap();
    assert_eq!(first, second);
    assert_eq!(first.sent, 1, "the held tick is counted: {first:?}");
}

#[test]
fn a_tick_that_overruns_skips_the_ticks_it_missed_and_returns_to_the_grid() {
    let mut readers = Readers::new();
    readers.camera("scene", || Some(frame()));
    let captures = Arc::new(Mutex::new(Vec::new()));
    let sink = Arc::clone(&captures);
    let handle = run::start(&readers, 50.0, Clock::new(), move |capture| {
        let mut captures = sink.lock().unwrap();
        captures.push(capture);
        if captures.len() == 3 {
            // Three and a half periods in one send.
            thread::sleep(Duration::from_millis(70));
        }
        ControlFlow::Continue(true)
    })
    .unwrap();
    let captures = collect(&handle, &captures, 15);

    assert!(handle.stats().missed_ticks >= 2, "{:?}", handle.stats());
    for (index, (_, off)) in grid(&captures, 20_000).into_iter().enumerate() {
        // The tick fired late at once after the overrun; the rest are on
        // the grid.
        if index != 3 {
            assert!(off < 5_000, "capture {index} is {off} µs off the grid");
        }
    }
}

#[test]
fn a_failed_send_is_counted_and_a_break_ends_the_run() {
    let mut readers = Readers::new();
    readers.state(|| Some(json!({})));
    let sends = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&sends);
    let handle = run::start(&readers, 200.0, Clock::new(), move |_| {
        match counter.fetch_add(1, Ordering::SeqCst) {
            0 | 1 => ControlFlow::Continue(false),
            2 => ControlFlow::Continue(true),
            _ => ControlFlow::Break(()),
        }
    })
    .unwrap();
    let stats = handle.wait();
    assert!(handle.stopped());
    assert_eq!((stats.send_errors, stats.sent), (2, 1));
    assert_eq!(sends.load(Ordering::SeqCst), 4);
}

#[test]
fn a_reader_with_nothing_or_one_that_panics_leaves_the_tick_empty() {
    let mut readers = Readers::new();
    let reads = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&reads);
    readers.camera("scene", move || {
        if counter.fetch_add(1, Ordering::SeqCst).is_multiple_of(2) {
            panic!("the camera fell over");
        }
        None
    });
    let (handle, captures) = recorded(&readers, 100.0);
    while reads.load(Ordering::SeqCst) < 6 {
        thread::sleep(Duration::from_millis(5));
    }
    handle.stop();
    let stats = handle.wait();
    assert!(captures.lock().unwrap().is_empty());
    let scene = &stats.readers[0];
    assert!(scene.failed >= 2 && scene.empty >= 2, "{scene:?}");
    assert_eq!(stats.sent, 0);
    assert!(stats.empty_ticks >= 4, "{stats:?}");
}

#[test]
fn a_rate_not_above_zero_or_no_readers_is_refused() {
    let mut readers = Readers::new();
    let none = |_| ControlFlow::Continue(true);
    assert_eq!(
        run::start(&readers, 10.0, Clock::new(), none).err(),
        Some(RunError::NoReaders)
    );
    readers.state(|| None);
    for hz in [0.0, -5.0, f64::NAN, f64::INFINITY, 1e9] {
        assert!(
            matches!(
                run::start(&readers, hz, Clock::new(), none),
                Err(RunError::InvalidRate { .. })
            ),
            "hz={hz}"
        );
    }
}

// ── A robot's run ────────────────────────────────────────────────────────

const API_URL: &str = "http://localhost:8080";

/// A local runtime's HTTP API and signaling, serving one session of a model
/// with one camera, that states its rate.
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
                "capabilities": {"protocol_version": "1.0", "emission_fps": 50.0, "tracks": [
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
                "no route for {:?} {}",
                req.method, req.url
            ))),
        }
    }
}

/// The peer connection to the runtime: logs the stamp of each frame the
/// encoder takes and of each `observe`.
struct LoggingTransport {
    events: mpsc::UnboundedSender<PeerEvent>,
    frames: Mutex<Vec<i64>>,
    observes: Mutex<Vec<i64>>,
}

#[reactor_core::async_trait]
impl PeerTransport for LoggingTransport {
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
        if support::answer_join(&self.events, payload) {
            return Ok(());
        }
        let message = DataClientMessage::decode(payload).expect("a data message");
        if let Some(data_client_message::Payload::Command(command)) = message.payload {
            let data = command.data.map(struct_to_value).unwrap_or(Value::Null);
            if command.r#type == "observe" {
                let stamp = data["capture_time_us"].as_f64().unwrap() as i64;
                self.observes.lock().unwrap().push(stamp);
            }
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

    fn push_video_frame_with_metadata_at(
        &self,
        _: &str,
        _: &[u8],
        _: u32,
        _: u32,
        _: &[u8],
        capture_time_us: i64,
    ) {
        self.frames.lock().unwrap().push(capture_time_us);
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

/// A robot of the in-process runtime, not connected yet, and its transport.
fn robot() -> (Arc<Robot>, Arc<LoggingTransport>) {
    let (tx, mut rx) = mpsc::unbounded();
    let transport = Arc::new(LoggingTransport {
        events: tx,
        frames: Mutex::new(Vec::new()),
        observes: Mutex::new(Vec::new()),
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
    (robot, transport)
}

/// A robot of the in-process runtime, connected.
async fn connected() -> Arc<Robot> {
    let (robot, _) = robot();
    tokio::time::timeout(Duration::from_secs(5), robot.connect())
        .await
        .expect("connect() must not hang")
        .unwrap();
    robot
}

#[tokio::test(flavor = "multi_thread")]
async fn a_robot_runs_at_the_model_rate_and_sends_one_stamp_per_tick() {
    let (robot, transport) = robot();

    let mut readers = Readers::new();
    readers
        .camera("scene", || Some(frame()))
        .state(|| Some(json!({"q": [0.0]})));
    robot.set_readers(readers);
    assert_eq!(robot.start(None).err(), Some(RunError::NotConnected));

    tokio::time::timeout(Duration::from_secs(5), robot.connect())
        .await
        .expect("connect() must not hang")
        .unwrap();
    assert_eq!(robot.model_hz(), Some(50.0));

    // A reader for a camera the robot did not publish is refused.
    let mut unknown = Readers::new();
    unknown.camera("elbow", || Some(frame()));
    robot.set_readers(unknown);
    assert!(matches!(
        robot.start(None),
        Err(RunError::UnknownCamera { camera, .. }) if camera == "elbow"
    ));
    let mut readers = Readers::new();
    readers
        .camera("scene", || Some(frame()))
        .state(|| Some(json!({"q": [0.0]})));
    robot.set_readers(readers);

    let handle = robot.start(None).unwrap();
    assert_eq!(handle.stats().hz, 50.0);
    assert_eq!(
        robot.start(Some(10.0)).err(),
        Some(RunError::AlreadyRunning)
    );
    let deadline = Instant::now() + Duration::from_secs(10);
    while transport.observes.lock().unwrap().len() < 10 {
        assert!(Instant::now() < deadline, "the run must send");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    robot.stop();
    let stats = tokio::task::spawn_blocking(move || handle.wait())
        .await
        .unwrap();
    assert!(stats.sent >= 10);
    tokio::time::sleep(Duration::from_millis(100)).await;

    // Every frame the encoder took has the stamp of the state of its tick.
    let observes = transport.observes.lock().unwrap().clone();
    let frames = transport.frames.lock().unwrap().clone();
    assert!(!frames.is_empty());
    assert!(observes.windows(2).all(|w| w[0] < w[1]));
    for stamp in &frames {
        assert!(
            observes.contains(stamp),
            "frame {stamp} has no state of its stamp"
        );
    }

    // Stopped, it may start again; a disconnect stops it.
    let handle = robot.start(Some(20.0)).unwrap();
    robot.disconnect().await;
    let stopped = tokio::task::spawn_blocking(move || handle.wait()).await;
    assert!(stopped.is_ok());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_robot_refuses_to_start_again_until_its_stopped_run_has_ended() {
    let robot = connected().await;
    let (entered_tx, entered) = std::sync::mpsc::channel();
    let (release, released) = std::sync::mpsc::channel::<()>();
    let mut readers = Readers::new();
    // At 0.2 Hz a tick waits 2.5 s for its readers: the first one is held
    // in its read until released, and the tick with it.
    readers.state(move || {
        let _ = entered_tx.send(());
        let _ = released.recv();
        Some(json!({"q": [0.0]}))
    });
    robot.set_readers(readers);
    let handle = robot.start(Some(0.2)).unwrap();
    tokio::task::spawn_blocking(move || entered.recv_timeout(Duration::from_secs(5)))
        .await
        .unwrap()
        .unwrap();

    robot.stop();
    assert!(handle.stopped());
    assert_eq!(
        robot.start(Some(0.2)).err(),
        Some(RunError::AlreadyRunning),
        "the stopped run is still in its tick"
    );

    release.send(()).unwrap();
    let waiting = handle.clone();
    let stats = tokio::task::spawn_blocking(move || waiting.wait())
        .await
        .unwrap();
    assert!(handle.finished());
    assert_eq!(stats.sent, 1, "the held tick sent: {stats:?}");
    let again = robot.start(Some(0.2)).unwrap();
    robot.disconnect().await;
    assert!(again.stopped());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_run_started_as_the_robot_disconnects_is_refused_or_stopped() {
    for _ in 0..30 {
        let robot = connected().await;
        let mut readers = Readers::new();
        readers.state(|| Some(json!({"q": [0.0]})));
        robot.set_readers(readers);

        let barrier = Arc::new(std::sync::Barrier::new(2));
        let starting = {
            let (robot, barrier) = (Arc::clone(&robot), Arc::clone(&barrier));
            thread::spawn(move || {
                barrier.wait();
                robot.start(Some(50.0))
            })
        };
        tokio::task::spawn_blocking(move || barrier.wait())
            .await
            .unwrap();
        robot.disconnect().await;

        match starting.join().unwrap() {
            Err(error) => assert_eq!(error, RunError::NotConnected),
            Ok(handle) => {
                assert!(handle.stopped(), "a run left running after disconnect");
                let ended = tokio::task::spawn_blocking(move || handle.wait());
                tokio::time::timeout(Duration::from_secs(5), ended)
                    .await
                    .expect("the run ends once stopped")
                    .unwrap();
            }
        }
        assert_eq!(robot.start(Some(50.0)).err(), Some(RunError::NotConnected));
    }
}
