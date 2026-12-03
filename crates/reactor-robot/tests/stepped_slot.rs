//! In stepped mode a capture is one step request, with at most one step in
//! flight and a slot of one for the capture that waits: a newer capture
//! replaces the one waiting there, which is never sent.
//!
//! The steps go to a [`StepSink`] the test holds: each step stays in flight
//! until the test lets it end, so the test sees what is in flight and what
//! waits at every moment.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures::channel::oneshot;
use futures::future::BoxFuture;
use reactor_core::error::CoreError;
use reactor_core::step::StepOutput;
use reactor_robot::{
    Capture, CapturedFrame, Image, Slotted, StepDone, StepSink, StepStats, Stepper,
};
use serde_json::{json, Value};
use tokio::sync::mpsc;

/// What a step request carried, as the sink saw it.
#[derive(Debug, Clone, PartialEq)]
struct Request {
    capture_time_us: i64,
    frames: Vec<(String, i64)>,
    state: Option<Value>,
}

/// A step sink whose steps end when the test says so, and how.
struct HeldSteps {
    /// Each request, as it is sent.
    sent: mpsc::UnboundedSender<Request>,
    /// How each step in flight ends, set by the test.
    release: Mutex<Vec<oneshot::Sender<Result<StepOutput, CoreError>>>>,
    in_flight: Arc<AtomicUsize>,
    most_in_flight: Arc<AtomicUsize>,
}

impl HeldSteps {
    fn new() -> (Arc<Self>, mpsc::UnboundedReceiver<Request>) {
        let (sent, requests) = mpsc::unbounded_channel();
        let sink = Arc::new(Self {
            sent,
            release: Mutex::default(),
            in_flight: Arc::default(),
            most_in_flight: Arc::default(),
        });
        (sink, requests)
    }

    /// Ends the step in flight with `outcome`.
    fn end(&self, outcome: Result<StepOutput, CoreError>) {
        let release = self
            .release
            .lock()
            .unwrap()
            .pop()
            .expect("no step in flight");
        release.send(outcome).unwrap();
    }
}

impl StepSink for HeldSteps {
    fn step(
        &self,
        capture: Capture,
        earlier: Vec<CapturedFrame>,
    ) -> BoxFuture<'static, Result<StepOutput, CoreError>> {
        // No history is set: a replaced capture leaves no frame behind.
        assert!(earlier.is_empty());
        let now = self.in_flight.fetch_add(1, Ordering::SeqCst) + 1;
        self.most_in_flight.fetch_max(now, Ordering::SeqCst);
        let (release, released) = oneshot::channel();
        self.release.lock().unwrap().push(release);
        let request = Request {
            capture_time_us: capture.capture_time_us(),
            frames: capture
                .frames()
                .iter()
                .map(|f| (f.track.clone(), f.capture_time_us))
                .collect(),
            state: capture.captured_state().cloned(),
        };
        self.sent.send(request).unwrap();
        let in_flight = Arc::clone(&self.in_flight);
        Box::pin(async move {
            let outcome = released.await.unwrap_or(Err(CoreError::Aborted));
            in_flight.fetch_sub(1, Ordering::SeqCst);
            outcome
        })
    }
}

fn output(step: u64) -> StepOutput {
    StepOutput {
        step,
        tracks: Vec::new(),
        elapsed: 0.01,
        files: Vec::new(),
        error: None,
        data: None,
    }
}

fn capture(stamp: i64) -> Capture {
    let mut capture = Capture::at(stamp).unwrap();
    capture
        .frame("scene", Image::rgb8(1, 1, &[1, 2, 3]))
        .unwrap();
    capture.state(json!({"q": stamp})).unwrap();
    capture
}

/// Starts driving `stepper`'s steps into `sink`; each step's capture stamp
/// and whether it worked reach the returned receiver.
fn drive(
    stepper: &Stepper,
    sink: Arc<HeldSteps>,
) -> (
    tokio::task::JoinHandle<()>,
    mpsc::UnboundedReceiver<(i64, bool)>,
) {
    let (done_tx, done_rx) = mpsc::unbounded_channel();
    let done: StepDone = Box::new(move |stamp, outcome| {
        let _ = done_tx.send((stamp, outcome.is_ok()));
    });
    let driver = stepper.driver();
    let task = tokio::spawn(async move { driver.drive(sink.as_ref(), done).await });
    (task, done_rx)
}

async fn next<T>(rx: &mut mpsc::UnboundedReceiver<T>) -> T {
    tokio::time::timeout(Duration::from_secs(5), rx.recv())
        .await
        .expect("timed out")
        .expect("closed")
}

async fn nothing<T: std::fmt::Debug>(rx: &mut mpsc::UnboundedReceiver<T>) {
    let got = tokio::time::timeout(Duration::from_millis(50), rx.recv()).await;
    assert!(got.is_err(), "expected nothing, got {got:?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn at_most_one_step_in_flight_and_one_capture_waiting_the_newest() {
    let stepper = Stepper::new();
    let (sink, mut requests) = HeldSteps::new();
    let (_task, mut done) = drive(&stepper, Arc::clone(&sink));

    assert_eq!(stepper.submit(capture(1)), Slotted::Next);
    let first = next(&mut requests).await;
    assert_eq!(
        first,
        Request {
            capture_time_us: 1,
            frames: vec![("scene".into(), 1)],
            state: Some(json!({"q": 1})),
        }
    );
    assert_eq!(stepper.in_flight(), Some(1));

    // While step 1 runs, captures wait in the slot, each newer one replacing
    // the one there; none is sent.
    assert_eq!(stepper.submit(capture(2)), Slotted::Waiting);
    assert_eq!(
        stepper.submit(capture(3)),
        Slotted::Replaced {
            replaced_capture_time_us: 2
        }
    );
    assert_eq!(
        stepper.submit(capture(4)),
        Slotted::Replaced {
            replaced_capture_time_us: 3
        }
    );
    assert_eq!(stepper.waiting(), Some(4));
    nothing(&mut requests).await;

    // Step 1 ends: the capture waiting, the newest, starts the next.
    sink.end(Ok(output(1)));
    assert_eq!(next(&mut done).await, (1, true));
    assert_eq!(next(&mut requests).await.capture_time_us, 4);
    assert_eq!(stepper.in_flight(), Some(4));
    assert_eq!(stepper.waiting(), None);

    // Nothing waits: once step 4 ends, no step runs.
    sink.end(Ok(output(2)));
    assert_eq!(next(&mut done).await, (4, true));
    nothing(&mut requests).await;
    assert_eq!(stepper.in_flight(), None);

    assert_eq!(sink.most_in_flight.load(Ordering::SeqCst), 1);
    assert_eq!(
        stepper.stats(),
        StepStats {
            submitted: 4,
            replaced: 2,
            started: 2,
            completed: 2,
            failed: 0,
            earlier_frames: 0,
        }
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_capture_sent_while_no_step_runs_steps_at_once() {
    let stepper = Stepper::new();
    let (sink, mut requests) = HeldSteps::new();
    let (_task, mut done) = drive(&stepper, Arc::clone(&sink));

    for stamp in [10, 20, 30] {
        assert_eq!(stepper.submit(capture(stamp)), Slotted::Next);
        assert_eq!(next(&mut requests).await.capture_time_us, stamp);
        sink.end(Ok(output(stamp as u64)));
        assert_eq!(next(&mut done).await, (stamp, true));
    }
    assert_eq!(stepper.stats().replaced, 0);
    assert_eq!(sink.most_in_flight.load(Ordering::SeqCst), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_failed_step_does_not_stop_the_next() {
    let stepper = Stepper::new();
    let (sink, mut requests) = HeldSteps::new();
    let (_task, mut done) = drive(&stepper, Arc::clone(&sink));

    stepper.submit(capture(1));
    next(&mut requests).await;
    stepper.submit(capture(2));
    sink.end(Err(CoreError::StepRefused {
        message: "no robot state".into(),
        entry: None,
    }));
    assert_eq!(next(&mut done).await, (1, false));

    assert_eq!(next(&mut requests).await.capture_time_us, 2);
    sink.end(Ok(output(1)));
    assert_eq!(next(&mut done).await, (2, true));
    let stats = stepper.stats();
    assert_eq!((stats.completed, stats.failed), (1, 1));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_capture_sent_from_the_done_callback_goes_next() {
    let stepper = Arc::new(Stepper::new());
    let (sink, mut requests) = HeldSteps::new();
    let again = Arc::clone(&stepper);
    let done: StepDone = Box::new(move |stamp, _| {
        if stamp == 1 {
            assert_eq!(again.submit(capture(2)), Slotted::Next);
        }
    });
    let driver = stepper.driver();
    let steps = Arc::clone(&sink);
    tokio::spawn(async move { driver.drive(steps.as_ref(), done).await });

    stepper.submit(capture(1));
    next(&mut requests).await;
    sink.end(Ok(output(1)));
    assert_eq!(next(&mut requests).await.capture_time_us, 2);
}

#[tokio::test(flavor = "multi_thread")]
async fn clearing_drops_the_capture_waiting_and_lets_the_step_in_flight_end() {
    let stepper = Stepper::new();
    let (sink, mut requests) = HeldSteps::new();
    let (_task, mut done) = drive(&stepper, Arc::clone(&sink));

    stepper.submit(capture(1));
    next(&mut requests).await;
    stepper.submit(capture(2));
    assert_eq!(stepper.clear(), Some(2));
    sink.end(Err(CoreError::Aborted));
    assert_eq!(next(&mut done).await, (1, false));
    nothing(&mut requests).await;
    assert_eq!(stepper.stats().replaced, 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn dropping_the_stepper_ends_the_driver_without_sending_what_waits() {
    let stepper = Stepper::new();
    let (sink, mut requests) = HeldSteps::new();
    let (task, mut done) = drive(&stepper, Arc::clone(&sink));

    stepper.submit(capture(1));
    next(&mut requests).await;
    stepper.submit(capture(2));
    drop(stepper);

    // The step in flight still ends; the capture that waited never goes.
    sink.end(Ok(output(1)));
    assert_eq!(next(&mut done).await, (1, true));
    tokio::time::timeout(Duration::from_secs(5), task)
        .await
        .expect("the driver did not end")
        .unwrap();
    nothing(&mut requests).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn an_idle_driver_ends_once_the_stepper_is_dropped() {
    let stepper = Stepper::new();
    let (sink, _requests) = HeldSteps::new();
    let (task, _done) = drive(&stepper, sink);
    tokio::time::sleep(Duration::from_millis(20)).await;
    drop(stepper);
    tokio::time::timeout(Duration::from_secs(5), task)
        .await
        .expect("the driver did not end")
        .unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn two_drivers_never_run_two_steps_together() {
    let stepper = Stepper::new();
    let (sink, mut requests) = HeldSteps::new();
    let (_first, mut done_first) = drive(&stepper, Arc::clone(&sink));
    let (_second, mut done_second) = drive(&stepper, Arc::clone(&sink));

    stepper.submit(capture(1));
    assert_eq!(next(&mut requests).await.capture_time_us, 1);
    // A capture submitted while step 1 runs waits, whichever driver is free.
    stepper.submit(capture(2));
    nothing(&mut requests).await;
    assert_eq!(stepper.waiting(), Some(2));

    sink.end(Ok(output(1)));
    assert_eq!(next(&mut requests).await.capture_time_us, 2);
    sink.end(Ok(output(2)));
    let mut ended = Vec::new();
    for _ in 0..2 {
        tokio::select! {
            Some(step) = done_first.recv() => ended.push(step.0),
            Some(step) = done_second.recv() => ended.push(step.0),
        }
    }
    ended.sort_unstable();
    assert_eq!(ended, [1, 2]);
    assert_eq!(sink.most_in_flight.load(Ordering::SeqCst), 1);
}
