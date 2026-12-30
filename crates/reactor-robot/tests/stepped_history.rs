//! In stepped mode, a model whose observation holds a history builds that
//! window from the frames and the states each step request carries. With a
//! history above 1, the captures replaced in the slot while a step runs keep
//! theirs, and the next request carries, ahead of its capture's and in stamp
//! order, those nearest the instants of the window since the last request.
//!
//! The steps go to a [`StepSink`] the test holds, as in `stepped_slot`: each
//! step stays in flight until the test lets it end, or is refused before it
//! sends anything when the test says so.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures::channel::oneshot;
use reactor_core::error::CoreError;
use reactor_core::step::StepOutput;
use reactor_robot::{
    request_frames, Capture, Earlier, Image, Slotted, StepAttempt, StepDone, StepSink, Stepper,
};
use serde_json::json;
use tokio::sync::mpsc;

/// The frames one step request carried, in the order they went out, by
/// camera and stamp, the stamps of its states, and the stamp of its capture.
#[derive(Debug, Clone, PartialEq)]
struct Request {
    capture_time_us: i64,
    frames: Vec<(String, i64)>,
    states: Vec<i64>,
}

struct HeldSteps {
    sent: mpsc::UnboundedSender<Request>,
    release: Mutex<Vec<oneshot::Sender<Result<StepOutput, CoreError>>>>,
    /// How many of the next steps to refuse before they send anything.
    refuse: AtomicUsize,
}

impl HeldSteps {
    fn new() -> (Arc<Self>, mpsc::UnboundedReceiver<Request>) {
        let (sent, requests) = mpsc::unbounded_channel();
        let sink = Arc::new(Self {
            sent,
            release: Mutex::default(),
            refuse: AtomicUsize::new(0),
        });
        (sink, requests)
    }

    fn end(&self) {
        let release = self
            .release
            .lock()
            .unwrap()
            .pop()
            .expect("no step in flight");
        release.send(Ok(output())).unwrap();
    }
}

impl StepSink for HeldSteps {
    fn step(&self, capture: Capture, earlier: &Earlier) -> StepAttempt {
        let refuse = self
            .refuse
            .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |n| n.checked_sub(1))
            .is_ok();
        if refuse {
            return StepAttempt::Refused(CoreError::InvalidState("not ready".into()));
        }
        let (release, released) = oneshot::channel();
        self.release.lock().unwrap().push(release);
        let frames = request_frames(&capture, &earlier.frames)
            .into_iter()
            .map(|f| (f.track.clone(), f.capture_time_us))
            .collect();
        let own = capture.captured_state();
        let states = earlier
            .states
            .iter()
            .map(|earlier| (earlier.capture_time_us, &earlier.state))
            .chain(own.map(|state| (capture.capture_time_us(), state)))
            .map(|(stamp, state)| {
                assert_eq!(state["stamp"], stamp, "a state goes with its own stamp");
                stamp
            })
            .collect();
        self.sent
            .send(Request {
                capture_time_us: capture.capture_time_us(),
                frames,
                states,
            })
            .unwrap();
        StepAttempt::Sent(Box::pin(async move {
            released.await.unwrap_or(Err(CoreError::Aborted))
        }))
    }
}

fn output() -> StepOutput {
    StepOutput {
        step: 0,
        tracks: Vec::new(),
        elapsed: 0.01,
        files: Vec::new(),
        error: None,
        data: None,
    }
}

/// A capture stamped `stamp` with a frame of each camera in `cameras` and a
/// state that says its stamp.
fn capture(stamp: i64, cameras: &[&str]) -> Capture {
    let mut capture = frames_only(stamp, cameras);
    capture.state(json!({ "stamp": stamp })).unwrap();
    capture
}

/// A capture stamped `stamp` with a frame of each camera in `cameras`.
fn frames_only(stamp: i64, cameras: &[&str]) -> Capture {
    let mut capture = Capture::at(stamp).unwrap();
    for camera in cameras {
        capture
            .frame(camera, Image::rgb8(1, 1, &[1, 2, 3]))
            .unwrap();
    }
    capture
}

fn drive(stepper: &Stepper, sink: Arc<HeldSteps>) -> mpsc::UnboundedReceiver<i64> {
    let (done_tx, done_rx) = mpsc::unbounded_channel();
    let done: StepDone = Box::new(move |stamp, _| {
        let _ = done_tx.send(stamp);
    });
    let driver = stepper.driver();
    tokio::spawn(async move { driver.drive(sink.as_ref(), done).await });
    done_rx
}

/// Waits for the stepper to count `count` earlier frames: it counts those of
/// a request once the sink took it, so after the test may have read it.
async fn earlier_frames_reach(stepper: &Stepper, count: u64) {
    let reached = tokio::time::timeout(Duration::from_secs(5), async {
        while stepper.stats().earlier_frames != count {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    })
    .await;
    assert!(
        reached.is_ok(),
        "earlier_frames is {}, not {count}",
        stepper.stats().earlier_frames
    );
}

async fn next<T>(rx: &mut mpsc::UnboundedReceiver<T>) -> T {
    tokio::time::timeout(Duration::from_secs(5), rx.recv())
        .await
        .expect("timed out")
        .expect("closed")
}

fn scene(stamps: &[i64]) -> Vec<(String, i64)> {
    stamps.iter().map(|&s| ("scene".to_string(), s)).collect()
}

/// Waits for the step in flight to start, sends a capture stamped each of
/// `stamps` while it runs, then ends it, and returns the next request: the
/// one of the last capture.
async fn step_then_send(
    stepper: &Stepper,
    sink: &HeldSteps,
    requests: &mut mpsc::UnboundedReceiver<Request>,
    done: &mut mpsc::UnboundedReceiver<i64>,
    cameras: &[&str],
    stamps: impl Iterator<Item = i64>,
) -> Request {
    let first = next(requests).await;
    for stamp in stamps {
        stepper.submit(capture(stamp, cameras));
    }
    sink.end();
    assert_eq!(next(done).await, first.capture_time_us);
    next(requests).await
}

#[tokio::test(flavor = "multi_thread")]
async fn the_request_carries_the_frames_since_the_last_one_in_order() {
    let stepper = Stepper::new();
    // Four instants, 100 us apart.
    stepper.set_history(4, Some(100));
    let (sink, mut requests) = HeldSteps::new();
    let mut done = drive(&stepper, Arc::clone(&sink));

    assert_eq!(stepper.submit(capture(0, &["scene"])), Slotted::Next);
    // While step 0 runs, captures every 30 us from 100 to 400; the one of
    // 400 waits, and the others are replaced.
    let second = step_then_send(
        &stepper,
        &sink,
        &mut requests,
        &mut done,
        &["scene"],
        (0..=10).map(|i| 100 + 30 * i),
    )
    .await;
    // The instants at 300, 200 and 100 take the frames nearest them, ahead of
    // the capture's own, oldest first.
    assert_eq!(
        second,
        Request {
            capture_time_us: 400,
            frames: scene(&[100, 190, 310, 400]),
            states: vec![100, 190, 310, 400],
        }
    );
    earlier_frames_reach(&stepper, 3).await;

    // The next request carries only frames since this one: the instant at
    // 510 takes 520, and the one at 410 is nearer the 400 already sent than
    // any frame since.
    for stamp in [430, 490, 520, 610] {
        stepper.submit(capture(stamp, &["scene"]));
    }
    sink.end();
    assert_eq!(next(&mut done).await, 400);
    assert_eq!(
        next(&mut requests).await,
        Request {
            capture_time_us: 610,
            frames: scene(&[520, 610]),
            states: vec![520, 610],
        }
    );
    earlier_frames_reach(&stepper, 4).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn each_camera_takes_its_own_frames_and_the_request_keeps_stamp_order() {
    let stepper = Stepper::new();
    stepper.set_history(3, Some(100));
    let (sink, mut requests) = HeldSteps::new();
    let mut done = drive(&stepper, Arc::clone(&sink));

    stepper.submit(capture(0, &["scene", "wrist"]));
    let first = next(&mut requests).await;
    // The wrist misses the capture of 200.
    stepper.submit(capture(100, &["scene", "wrist"]));
    stepper.submit(capture(200, &["scene"]));
    stepper.submit(capture(300, &["scene", "wrist"]));
    sink.end();
    assert_eq!(next(&mut done).await, first.capture_time_us);
    assert_eq!(
        next(&mut requests).await,
        Request {
            capture_time_us: 300,
            frames: vec![
                ("scene".into(), 100),
                ("wrist".into(), 100),
                ("scene".into(), 200),
                ("scene".into(), 300),
                ("wrist".into(), 300),
            ],
            states: vec![100, 200, 300],
        }
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn with_a_history_of_1_or_no_period_a_replaced_capture_sends_nothing() {
    for (history, period_us) in [(1, Some(100)), (4, None)] {
        let stepper = Stepper::new();
        stepper.set_history(history, period_us);
        let (sink, mut requests) = HeldSteps::new();
        let mut done = drive(&stepper, Arc::clone(&sink));

        stepper.submit(capture(0, &["scene"]));
        let second = step_then_send(
            &stepper,
            &sink,
            &mut requests,
            &mut done,
            &["scene"],
            [100, 200, 300].into_iter(),
        )
        .await;
        assert_eq!(second.frames, scene(&[300]), "{history} {period_us:?}");
        assert_eq!(second.states, [300], "{history} {period_us:?}");
        assert_eq!(stepper.stats().earlier_frames, 0);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn clearing_drops_the_frames_and_states_kept() {
    let stepper = Stepper::new();
    stepper.set_history(4, Some(100));
    let (sink, mut requests) = HeldSteps::new();
    let mut done = drive(&stepper, Arc::clone(&sink));

    stepper.submit(capture(0, &["scene"]));
    let first = next(&mut requests).await;
    stepper.submit(capture(100, &["scene"]));
    stepper.submit(capture(200, &["scene"]));
    stepper.clear();
    stepper.submit(capture(300, &["scene"]));
    sink.end();
    assert_eq!(next(&mut done).await, first.capture_time_us);
    assert_eq!(
        next(&mut requests).await,
        Request {
            capture_time_us: 300,
            frames: scene(&[300]),
            states: vec![300],
        }
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_capture_with_no_state_still_sends_the_states_since_the_last_request() {
    let stepper = Stepper::new();
    stepper.set_history(3, Some(100));
    let (sink, mut requests) = HeldSteps::new();
    let mut done = drive(&stepper, Arc::clone(&sink));

    stepper.submit(capture(0, &["scene"]));
    let first = next(&mut requests).await;
    // The capture of 200 has no state either: the instants at 200 and 100
    // both find the state of 110 nearest, which goes once.
    stepper.submit(capture(110, &["scene"]));
    stepper.submit(frames_only(200, &["scene"]));
    stepper.submit(frames_only(300, &["scene"]));
    sink.end();
    assert_eq!(next(&mut done).await, first.capture_time_us);
    let second = next(&mut requests).await;
    assert_eq!(second.frames, scene(&[110, 200, 300]));
    assert_eq!(second.states, [110]);

    // The state of 110 is the last the model holds, not the capture of 300's:
    // the instant at 300 takes the state of 310, not one sent already.
    stepper.submit(capture(310, &["scene"]));
    stepper.submit(capture(400, &["scene"]));
    sink.end();
    assert_eq!(next(&mut done).await, 300);
    assert_eq!(next(&mut requests).await.states, [310, 400]);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_camera_missing_from_the_capture_still_sends_its_frames_since_the_last_request() {
    let stepper = Stepper::new();
    stepper.set_history(3, Some(100));
    let (sink, mut requests) = HeldSteps::new();
    let mut done = drive(&stepper, Arc::clone(&sink));

    stepper.submit(capture(0, &["scene", "wrist"]));
    let first = next(&mut requests).await;
    // The wrist misses the capture of 300, the one the request is for: the
    // instants at 200 and 100 still take its frames, from the capture's stamp.
    stepper.submit(capture(100, &["scene", "wrist"]));
    stepper.submit(capture(200, &["scene", "wrist"]));
    stepper.submit(capture(300, &["scene"]));
    sink.end();
    assert_eq!(next(&mut done).await, first.capture_time_us);
    assert_eq!(
        next(&mut requests).await,
        Request {
            capture_time_us: 300,
            frames: vec![
                ("scene".into(), 100),
                ("wrist".into(), 100),
                ("scene".into(), 200),
                ("wrist".into(), 200),
                ("scene".into(), 300),
            ],
            states: vec![100, 200, 300],
        }
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn frames_stamped_out_of_order_go_out_in_stamp_order() {
    let stepper = Stepper::new();
    stepper.set_history(3, Some(100));
    let (sink, mut requests) = HeldSteps::new();
    let mut done = drive(&stepper, Arc::clone(&sink));

    stepper.submit(capture(0, &["scene"]));
    let first = next(&mut requests).await;
    // Each camera stamps its own frames, and the wrist's is added first.
    let stamped = |stamp: i64, wrist: i64, scene: i64| {
        let mut capture = Capture::at(stamp).unwrap();
        let image = Image::rgb8(1, 1, &[1, 2, 3]);
        capture.frame_at("wrist", image, wrist).unwrap();
        capture.frame_at("scene", image, scene).unwrap();
        capture
    };
    stepper.submit(stamped(200, 210, 190));
    stepper.submit(stamped(400, 410, 390));
    sink.end();
    assert_eq!(next(&mut done).await, first.capture_time_us);
    // Kept frames and the capture's own, together in stamp order.
    assert_eq!(
        next(&mut requests).await,
        Request {
            capture_time_us: 400,
            frames: vec![
                ("scene".into(), 190),
                ("wrist".into(), 210),
                ("scene".into(), 390),
                ("wrist".into(), 410),
            ],
            states: vec![],
        }
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_step_refused_before_sending_keeps_what_it_took_for_the_next_request() {
    let stepper = Stepper::new();
    stepper.set_history(4, Some(100));
    let (sink, mut requests) = HeldSteps::new();
    let mut done = drive(&stepper, Arc::clone(&sink));

    stepper.submit(capture(0, &["scene"]));
    let first = next(&mut requests).await;
    for stamp in (0..=10).map(|i| 100 + 30 * i) {
        stepper.submit(capture(stamp, &["scene"]));
    }
    // The step of 400 is refused before it sends anything.
    sink.refuse.store(1, Ordering::SeqCst);
    sink.end();
    assert_eq!(next(&mut done).await, first.capture_time_us);
    assert_eq!(next(&mut done).await, 400);
    assert_eq!(stepper.stats().earlier_frames, 0);

    // The next request picks from every frame kept before the refusal, and
    // against the last frame actually sent, 0, not the refused 400.
    stepper.submit(capture(500, &["scene"]));
    assert_eq!(
        next(&mut requests).await,
        Request {
            capture_time_us: 500,
            frames: scene(&[190, 310, 370, 500]),
            states: vec![190, 310, 370, 500],
        }
    );
    earlier_frames_reach(&stepper, 3).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_capture_brings_its_own_past_frames_in_stamp_order() {
    let stepper = Stepper::new();
    // Four instants, 100 us apart.
    stepper.set_history(4, Some(100));
    let (sink, mut requests) = HeldSteps::new();
    let mut done = drive(&stepper, Arc::clone(&sink));
    // A simulator that played three rows between two requests: each row's
    // frame of each camera, newest first.
    let played = |newest: i64| {
        let mut capture = capture(newest, &["scene", "wrist"]);
        for past in [newest - 100, newest - 200, newest - 300] {
            for camera in ["scene", "wrist"] {
                let image = Image::rgb8(1, 1, &[1, 2, 3]);
                capture.frame_at(camera, image, past).unwrap();
            }
        }
        capture
    };
    let both = |stamps: &[i64]| -> Vec<(String, i64)> {
        let cameras = |s: &i64| [("scene".to_owned(), *s), ("wrist".to_owned(), *s)];
        stamps.iter().flat_map(cameras).collect()
    };

    assert_eq!(stepper.submit(played(1_000)), Slotted::Next);
    let first = next(&mut requests).await;
    assert_eq!(first.frames, both(&[700, 800, 900, 1_000]));
    assert_eq!(first.states, [1_000]);

    // One captured meanwhile and replaced has nothing nearer the instants of
    // the window than the past frames the next capture brings itself.
    stepper.submit(capture(1_240, &["scene", "wrist"]));
    stepper.submit(played(1_500));
    sink.end();
    assert_eq!(next(&mut done).await, 1_000);
    let second = next(&mut requests).await;
    assert_eq!(second.frames, both(&[1_200, 1_300, 1_400, 1_500]));
    assert_eq!(stepper.stats().earlier_frames, 0);
}
