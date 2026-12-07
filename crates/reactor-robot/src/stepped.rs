//! Sending a [`Capture`] in stepped mode: one step request per capture, at
//! most one step in flight, and a slot of one for the capture that waits.
//!
//! In a stepped session the model runs its policy once per step request, on
//! the capture the request carries: its frames, stamped with the capture's
//! `capture_time_us`, and its state as the request's `observe {capture_time_us,
//! state}` call. Nothing arrives between requests, so the model has nothing
//! to synchronize: what it steps on is exactly what the robot sent.
//!
//! A robot captures faster than a policy steps, and a policy wants the newest
//! observation, not a backlog of old ones. So the [`Stepper`] keeps at most
//! one step in flight and one capture waiting: a capture sent while no step
//! runs goes next; one sent while a step runs waits in the slot; and one sent
//! while the slot is taken replaces the capture there, which is dropped,
//! never sent, and counted. Once the step in flight ends, whatever its
//! outcome, the capture in the slot, if any, starts the next.
//!
//! Sending never waits: [`Stepper::submit`] only fills the slot. The steps
//! run on [`StepDriver::drive`], a future the host spawns once on its async
//! runtime, next to what feeds the robot its transport's events
//! ([`Robot::keep_stepping`](crate::Robot::keep_stepping)). Without it
//! running, a capture waits in the slot until a newer one replaces it.
//!
//! A capture's frames reach the runtime as its step begins, just before its
//! request, never while it waits: a capture replaced in the slot sends
//! nothing at all.
//!
//! A model whose observation holds a history, more than one instant spaced by
//! its period (the `history` and `period_us` of its `joined` answer, set with
//! [`Stepper::set_history`]), builds that window from the frames the requests
//! carry. A request with only its capture's frames would leave the instants
//! between two steps to be filled by repeating the frames nearest them. So,
//! with a history above 1, a capture replaced in the slot keeps its frames,
//! and the next step's request carries, ahead of its capture's frames and in
//! stamp order, those nearest the instants of the window that fall since the
//! last request: at most `history - 1` per camera, and none the model already
//! holds a nearer frame for, the capture's own or the last request's. With a
//! history of 1, or no period, a replaced capture is dropped whole, as before.
//!
//! A step's result answers its capture: its data holds the fields of the
//! `actions` message every other connection receives for the step, and
//! [`deliver_step_actions`] hands them to the robot's actions thread, so the
//! robot gets the same [`Actions`](crate::Actions) as in a streamed session,
//! through the same callback and pending captures.

use std::collections::HashMap;
use std::future::poll_fn;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{Poll, Waker};

use futures::future::{ready, BoxFuture};
use reactor_core::error::CoreError;
use reactor_core::reactor::Reactor;
use reactor_core::step::{StepCommand, StepOutput};
use serde_json::{json, Value};

use crate::actions::StepActions;
use crate::capture::{Capture, CapturedFrame};
use crate::send::{to_bgra, OBSERVE};

/// Where a [`Stepper`] sends each capture: the step requests of a stepped
/// session.
pub trait StepSink: Send + Sync + 'static {
    /// Sends the step request of `capture`, and returns the future of the
    /// step's result.
    ///
    /// `earlier` are frames of captures sent since the last request, in stamp
    /// order, each older than the capture's frame of its camera, for the
    /// model's history window; empty with a history of 1. They go ahead of
    /// the capture's frames.
    ///
    /// Everything up to the request going out happens before this returns,
    /// on the caller's thread: the earlier frames, the capture's frames, then
    /// its request. Only the wait for the result is left to the future.
    fn step(
        &self,
        capture: Capture,
        earlier: Vec<CapturedFrame>,
    ) -> BoxFuture<'static, Result<StepOutput, CoreError>>;
}

/// The most frames a [`Stepper`] keeps from the captures replaced in its slot
/// since the last request, for the model's history. Past it, the oldest is
/// dropped.
pub const MAX_EARLIER_FRAMES: usize = 256;

/// The `observe` call a capture's state goes as in its step request, `None`
/// for a capture with no state.
pub fn observe_command(capture_time_us: i64, state: Option<Value>) -> Option<StepCommand> {
    state.map(|state| {
        StepCommand::new(
            OBSERVE,
            json!({"capture_time_us": capture_time_us, "state": state}),
        )
    })
}

impl StepSink for Arc<Reactor> {
    /// Checks the step first, so a step the core refuses (a session that is
    /// not a ready stepped one) leaves no frame behind; then pushes the
    /// earlier frames and the capture's, each stamped with its
    /// `capture_time_us` as the frame's own capture time, and begins the step
    /// with the `observe` call, so the frames go out ahead of the request.
    fn step(
        &self,
        capture: Capture,
        earlier: Vec<CapturedFrame>,
    ) -> BoxFuture<'static, Result<StepOutput, CoreError>> {
        let capture_time_us = capture.capture_time_us();
        let (frames, state) = capture.into_parts();
        let commands: Vec<StepCommand> = observe_command(capture_time_us, state)
            .into_iter()
            .collect();
        if let Err(error) = self.check_step(&Value::Null, &commands) {
            return Box::pin(ready(Err(error)));
        }
        let mut bgra = Vec::new();
        for frame in earlier.iter().chain(&frames) {
            to_bgra(frame, &mut bgra);
            self.push_video_frame_with_metadata_at(
                &frame.track,
                &bgra,
                frame.width,
                frame.height,
                &[],
                frame.capture_time_us,
            );
        }
        let request = self.begin_step(Value::Null, commands);
        let reactor = Arc::clone(self);
        Box::pin(async move { reactor.send_step(request?).await })
    }
}

/// Where [`Stepper::submit`] put a capture.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Slotted {
    /// No step was in flight: the capture starts the next step.
    Next,
    /// A step is in flight: the capture waits in the slot for it to end.
    Waiting,
    /// A step is in flight and the slot was taken: the capture replaced the
    /// one there, stamped `replaced_capture_time_us`, which is dropped.
    Replaced {
        /// The stamp of the capture dropped from the slot.
        replaced_capture_time_us: i64,
    },
}

/// What a [`Stepper`] has done since it was created.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct StepStats {
    /// Captures handed to [`Stepper::submit`].
    pub submitted: u64,
    /// Captures dropped from the slot, replaced by a newer one or cleared,
    /// never sent.
    pub replaced: u64,
    /// Steps started: their request handed to the [`StepSink`].
    pub started: u64,
    /// Steps that ended with a result.
    pub completed: u64,
    /// Steps that ended with an error: refused, failed, or lost with the
    /// connection.
    pub failed: u64,
    /// Frames of captures replaced in the slot that a later request carried
    /// ahead of its capture's, for the model's history. Always 0 with a
    /// history of 1.
    pub earlier_frames: u64,
}

/// What is called with each step's outcome, on the task that drives the
/// steps: the stamp of its capture, and its result.
pub type StepDone = Box<dyn FnMut(i64, Result<StepOutput, CoreError>) + Send>;

/// The [`StepDone`] of a robot: hands the actions in each step's result to
/// `actions`, which delivers them as an `actions` message of a streamed
/// session ([`PolicyMessage::from_step`](crate::PolicyMessage::from_step)),
/// and logs a step that did not run or whose result never came and tells
/// `actions` of it, which ends the wait of its capture.
pub fn deliver_step_actions(actions: StepActions) -> StepDone {
    Box::new(move |capture_time_us, outcome| match outcome {
        Ok(output) => {
            log::debug!(
                "step {} of capture {capture_time_us} us took {:.3} s",
                output.step,
                output.elapsed
            );
            actions.deliver(capture_time_us, &output);
        }
        Err(error) => {
            log::warn!("the step of capture {capture_time_us} us failed: {error}");
            actions.fail(capture_time_us, &error);
        }
    })
}

/// The steps of a stepped robot: at most one in flight, and a slot of one for
/// the capture that waits for it.
///
/// Dropping it closes the slot: the capture waiting is dropped, and
/// [`StepDriver::drive`] returns once the step in flight, if any, ends.
pub struct Stepper {
    shared: Arc<Shared>,
}

/// What drives the steps of a [`Stepper`], from [`Stepper::driver`].
pub struct StepDriver {
    shared: Arc<Shared>,
}

#[derive(Default)]
struct Shared {
    slot: Mutex<Slot>,
    submitted: AtomicU64,
    replaced: AtomicU64,
    started: AtomicU64,
    completed: AtomicU64,
    failed: AtomicU64,
    earlier_frames: AtomicU64,
}

#[derive(Default)]
struct Slot {
    /// The capture that starts the next step.
    waiting: Option<Capture>,
    /// The stamp of the capture whose step is in flight.
    in_flight: Option<i64>,
    /// The tasks driving the steps, while they wait for a capture or for the
    /// step in flight to end.
    drivers: Vec<Waker>,
    closed: bool,
    /// The model's history window, when it holds more than one instant.
    window: Option<Window>,
    /// The frames of the captures replaced since the last request, while
    /// `window` is set, oldest first.
    earlier: Vec<CapturedFrame>,
    /// The stamp of the last frame a request carried, by camera.
    last_sent: HashMap<String, i64>,
}

/// The instants of a model's history window before the capture's own:
/// `extra` of them, `period_us` apart.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Window {
    extra: usize,
    period_us: i64,
}

impl Window {
    /// The window of a model with `history` instants `period_us` apart;
    /// `None` when it holds only the capture's own, or has no period.
    ///
    /// At most [`MAX_EARLIER_FRAMES`] instants before the capture's own are
    /// looked for, as no more frames are kept: a larger `history`, whether
    /// real or a malformed `joined`, costs no more than that per request.
    fn of(history: usize, period_us: Option<i64>) -> Option<Window> {
        let period_us = period_us.filter(|p| *p > 0)?;
        (history > 1).then_some(Window {
            extra: (history - 1).min(MAX_EARLIER_FRAMES),
            period_us,
        })
    }

    /// How far back from the newest capture a kept frame may be: one period
    /// past the oldest instant of the window.
    fn span_us(self) -> i64 {
        (self.extra as i64 + 1).saturating_mul(self.period_us)
    }

    /// Out of `earlier`, oldest first, the frames the request of `capture`
    /// carries ahead of its own, oldest first.
    ///
    /// For each camera of the capture, each instant of the window before the
    /// capture's frame of that camera, `k` periods earlier, takes the earlier
    /// frame of that camera nearest it, older than the capture's frame and
    /// newer than the last one sent; it is carried only if it is nearer the
    /// instant than both the capture's frame and the last one sent, which the
    /// model already holds. A frame nearest several instants goes once.
    fn pick(
        self,
        earlier: Vec<CapturedFrame>,
        capture: &Capture,
        last_sent: &HashMap<String, i64>,
    ) -> Vec<CapturedFrame> {
        let mut chosen = vec![false; earlier.len()];
        for newest in capture.frames() {
            let held = last_sent.get(&newest.track).copied();
            let candidates: Vec<usize> = (0..earlier.len())
                .filter(|&i| {
                    let frame = &earlier[i];
                    frame.track == newest.track
                        && frame.capture_time_us < newest.capture_time_us
                        && held.is_none_or(|h| frame.capture_time_us > h)
                })
                .collect();
            for k in 1..=self.extra {
                let instant = newest
                    .capture_time_us
                    .saturating_sub((k as i64).saturating_mul(self.period_us));
                let distance = |stamp: i64| stamp.abs_diff(instant);
                let Some(nearest) = candidates
                    .iter()
                    .copied()
                    .min_by_key(|&i| distance(earlier[i].capture_time_us))
                else {
                    break;
                };
                let theirs = distance(earlier[nearest].capture_time_us);
                if theirs < distance(newest.capture_time_us)
                    && held.is_none_or(|h| theirs < distance(h))
                {
                    chosen[nearest] = true;
                }
            }
        }
        earlier
            .into_iter()
            .zip(chosen)
            .filter_map(|(frame, chosen)| chosen.then_some(frame))
            .collect()
    }
}

impl Slot {
    /// Keeps the frames of `replaced`, a capture dropped from the slot for
    /// one stamped `newest_us`, while the window is set: in stamp order, and
    /// no older than the window's span before `newest_us`, nor more than
    /// [`MAX_EARLIER_FRAMES`].
    fn keep(&mut self, replaced: Capture, newest_us: i64) {
        let Some(window) = self.window else {
            return;
        };
        let (frames, _) = replaced.into_parts();
        for frame in frames {
            let at = self
                .earlier
                .partition_point(|f| f.capture_time_us <= frame.capture_time_us);
            self.earlier.insert(at, frame);
        }
        let oldest_us = newest_us.saturating_sub(window.span_us());
        self.earlier.retain(|f| f.capture_time_us >= oldest_us);
        let over = self.earlier.len().saturating_sub(MAX_EARLIER_FRAMES);
        self.earlier.drain(..over);
    }
}

impl Default for Stepper {
    fn default() -> Self {
        Self::new()
    }
}

impl Stepper {
    /// A stepper with no step in flight and an empty slot.
    pub fn new() -> Self {
        Self {
            shared: Arc::new(Shared::default()),
        }
    }

    /// What drives this stepper's steps. Drive one at a time: a second
    /// driver running at once takes captures in turn, not in addition, and
    /// waits for the step in flight to end before it starts another, so two
    /// steps never run together, but nothing is gained by it.
    pub fn driver(&self) -> StepDriver {
        StepDriver {
            shared: Arc::clone(&self.shared),
        }
    }

    /// Sets the model's history: `history` instants, the capture's own
    /// included, `period_us` apart, from its `joined` answer.
    ///
    /// With a history above 1 and a period, a capture replaced in the slot
    /// keeps its frames for the next request, which carries those nearest
    /// the instants of the window ([`stepped`](crate::stepped)). Otherwise, the
    /// default, a replaced capture is dropped whole, and any frames kept are
    /// dropped now.
    pub fn set_history(&self, history: usize, period_us: Option<i64>) {
        let mut slot = self.shared.slot.lock().unwrap();
        slot.window = Window::of(history, period_us);
        if slot.window.is_none() {
            slot.earlier.clear();
        }
    }

    /// Puts `capture` in the slot, without waiting, and returns where it
    /// went.
    ///
    /// The slot holds one capture: one already there, not started yet, is
    /// replaced and dropped, and counted in [`StepStats::replaced`]; with a
    /// history set ([`Stepper::set_history`]) its frames are kept for the
    /// next request. The capture starts a step once the step in flight, if
    /// any, ended.
    pub fn submit(&self, capture: Capture) -> Slotted {
        let shared = &self.shared;
        shared.submitted.fetch_add(1, Ordering::Relaxed);
        let newest_us = capture.capture_time_us();
        let mut slot = shared.slot.lock().unwrap();
        let replaced = slot.waiting.replace(capture);
        let slotted = match replaced {
            Some(old) => {
                shared.replaced.fetch_add(1, Ordering::Relaxed);
                let replaced_capture_time_us = old.capture_time_us();
                slot.keep(old, newest_us);
                Slotted::Replaced {
                    replaced_capture_time_us,
                }
            }
            None if slot.in_flight.is_some() => Slotted::Waiting,
            None => Slotted::Next,
        };
        let drivers = std::mem::take(&mut slot.drivers);
        drop(slot);
        drivers.into_iter().for_each(Waker::wake);
        slotted
    }

    /// Drops the capture waiting in the slot, if any, counted as replaced,
    /// and returns its stamp, with the frames kept for the next request; the
    /// next request carries the frames since then only. The step in flight
    /// is left to end on its own.
    pub fn clear(&self) -> Option<i64> {
        let mut slot = self.shared.slot.lock().unwrap();
        slot.earlier.clear();
        slot.last_sent.clear();
        let dropped = slot.waiting.take();
        drop(slot);
        let stamp = dropped.as_ref().map(Capture::capture_time_us);
        if stamp.is_some() {
            self.shared.replaced.fetch_add(1, Ordering::Relaxed);
        }
        stamp
    }

    /// The stamp of the capture whose step is in flight, if one is.
    pub fn in_flight(&self) -> Option<i64> {
        self.shared.slot.lock().unwrap().in_flight
    }

    /// The stamp of the capture waiting in the slot, if one is.
    pub fn waiting(&self) -> Option<i64> {
        self.shared
            .slot
            .lock()
            .unwrap()
            .waiting
            .as_ref()
            .map(Capture::capture_time_us)
    }

    /// What this stepper has done since it was created.
    pub fn stats(&self) -> StepStats {
        let shared = &self.shared;
        StepStats {
            submitted: shared.submitted.load(Ordering::Relaxed),
            replaced: shared.replaced.load(Ordering::Relaxed),
            started: shared.started.load(Ordering::Relaxed),
            completed: shared.completed.load(Ordering::Relaxed),
            failed: shared.failed.load(Ordering::Relaxed),
            earlier_frames: shared.earlier_frames.load(Ordering::Relaxed),
        }
    }
}

impl Drop for Stepper {
    fn drop(&mut self) {
        let mut slot = self.shared.slot.lock().unwrap();
        slot.closed = true;
        slot.waiting = None;
        slot.earlier.clear();
        let drivers = std::mem::take(&mut slot.drivers);
        drop(slot);
        drivers.into_iter().for_each(Waker::wake);
    }
}

impl StepDriver {
    /// Runs the steps: takes the capture in the slot, sends it to `sink`,
    /// waits for its result and hands it to `done`, then takes the next, one
    /// step at a time, until the [`Stepper`] is dropped.
    ///
    /// The capture leaves the slot as its step starts, with the frames kept
    /// for the model's history that its request carries, so the slot is free
    /// again for the one after it while the step runs. A step that fails does
    /// not stop the steps: the next capture starts the next step all the
    /// same.
    pub async fn drive(self, sink: &dyn StepSink, mut done: StepDone) {
        while let Some((capture, earlier)) = self.next().await {
            let capture_time_us = capture.capture_time_us();
            self.shared.started.fetch_add(1, Ordering::Relaxed);
            self.shared
                .earlier_frames
                .fetch_add(earlier.len() as u64, Ordering::Relaxed);
            let outcome = sink.step(capture, earlier).await;
            let counter = match &outcome {
                Ok(_) => &self.shared.completed,
                Err(_) => &self.shared.failed,
            };
            counter.fetch_add(1, Ordering::Relaxed);
            // Free before `done` runs, so a capture it sends goes next, and
            // wake any other driver that waits for the step to end.
            let drivers = {
                let mut slot = self.shared.slot.lock().unwrap();
                slot.in_flight = None;
                std::mem::take(&mut slot.drivers)
            };
            drivers.into_iter().for_each(Waker::wake);
            done(capture_time_us, outcome);
        }
    }

    /// Waits for a capture in the slot, takes it with the earlier frames its
    /// request carries, and marks its step in flight; `None` once the stepper
    /// is dropped.
    async fn next(&self) -> Option<(Capture, Vec<CapturedFrame>)> {
        poll_fn(|cx| {
            let mut slot = self.shared.slot.lock().unwrap();
            if slot.closed {
                return Poll::Ready(None);
            }
            // A step in flight, maybe another driver's, keeps the capture
            // waiting: at most one step runs at a time.
            let free = slot.in_flight.is_none();
            match slot.waiting.take_if(|_| free) {
                Some(capture) => {
                    slot.in_flight = Some(capture.capture_time_us());
                    let kept = std::mem::take(&mut slot.earlier);
                    let earlier = match slot.window {
                        Some(window) => window.pick(kept, &capture, &slot.last_sent),
                        None => Vec::new(),
                    };
                    for frame in capture.frames() {
                        slot.last_sent
                            .insert(frame.track.clone(), frame.capture_time_us);
                    }
                    Poll::Ready(Some((capture, earlier)))
                }
                None => {
                    slot.drivers.push(cx.waker().clone());
                    Poll::Pending
                }
            }
        })
        .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_window_looks_back_no_further_than_the_frames_kept() {
        let window = Window::of(usize::MAX, Some(10_000)).unwrap();
        assert_eq!(window.extra, MAX_EARLIER_FRAMES);
        assert_eq!(Window::of(3, Some(10_000)).unwrap().extra, 2);
        assert_eq!(Window::of(1, Some(10_000)), None);
    }

    #[test]
    fn the_state_goes_as_an_observe_call_with_the_capture_stamp() {
        let command = observe_command(42, Some(json!({"q": [1.0, 2.0]}))).unwrap();
        assert_eq!(command.command, "observe");
        assert_eq!(
            command.data,
            json!({"capture_time_us": 42, "state": {"q": [1.0, 2.0]}})
        );
        assert!(observe_command(42, None).is_none());
    }

    #[test]
    fn a_capture_waits_only_behind_a_step_in_flight() {
        let stepper = Stepper::new();
        let first = Capture::at(1).unwrap();
        assert_eq!(stepper.submit(first), Slotted::Next);
        // Not started yet: a newer capture replaces it.
        assert_eq!(
            stepper.submit(Capture::at(2).unwrap()),
            Slotted::Replaced {
                replaced_capture_time_us: 1
            }
        );
        assert_eq!(stepper.waiting(), Some(2));
        assert_eq!(stepper.clear(), Some(2));
        assert_eq!(stepper.waiting(), None);
        assert_eq!(stepper.stats().replaced, 2);
    }

    fn frame(track: &str, capture_time_us: i64) -> CapturedFrame {
        CapturedFrame {
            track: track.into(),
            width: 1,
            height: 1,
            format: crate::capture::PixelFormat::Rgb8,
            data: vec![0, 0, 0],
            capture_time_us,
        }
    }

    fn stamps(frames: &[CapturedFrame]) -> Vec<(String, i64)> {
        frames
            .iter()
            .map(|f| (f.track.clone(), f.capture_time_us))
            .collect()
    }

    fn scene_at(stamp: i64) -> Capture {
        let mut capture = Capture::at(stamp).unwrap();
        capture
            .frame("scene", crate::capture::Image::rgb8(1, 1, &[0, 0, 0]))
            .unwrap();
        capture
    }

    #[test]
    fn no_window_without_a_history_above_1_and_a_period() {
        assert_eq!(Window::of(1, Some(100)), None);
        assert_eq!(Window::of(4, None), None);
        assert_eq!(Window::of(4, Some(0)), None);
        assert_eq!(
            Window::of(4, Some(100)),
            Some(Window {
                extra: 3,
                period_us: 100
            })
        );
    }

    #[test]
    fn each_instant_takes_the_nearest_frame_once() {
        let window = Window::of(4, Some(100)).unwrap();
        // Frames every 30 us since 100; the capture at 400 has instants at
        // 300, 200 and 100.
        let earlier: Vec<_> = (0..10).map(|i| frame("scene", 100 + 30 * i)).collect();
        let picked = window.pick(earlier, &scene_at(400), &HashMap::new());
        assert_eq!(
            stamps(&picked),
            [
                ("scene".into(), 100),
                ("scene".into(), 190),
                ("scene".into(), 310)
            ]
        );
    }

    #[test]
    fn a_frame_the_model_holds_nearer_is_not_sent_again() {
        let window = Window::of(4, Some(100)).unwrap();
        // The last request carried 210, nearer the instants at 200 and 100
        // than any frame since; 290 is the one nearest 300.
        let earlier = vec![
            frame("scene", 250),
            frame("scene", 290),
            frame("scene", 390),
        ];
        let last_sent = HashMap::from([("scene".to_string(), 210)]);
        let picked = window.pick(earlier, &scene_at(400), &last_sent);
        assert_eq!(stamps(&picked), [("scene".into(), 290)]);
    }

    #[test]
    fn kept_frames_stay_in_order_within_the_span_and_the_cap() {
        let mut slot = Slot {
            window: Window::of(2, Some(100)),
            ..Slot::default()
        };
        slot.keep(scene_at(30), 300);
        slot.keep(scene_at(150), 300);
        slot.keep(scene_at(120), 300);
        // The span is two periods: 30 is too old for 300.
        assert_eq!(
            stamps(&slot.earlier),
            [("scene".into(), 120), ("scene".into(), 150)]
        );
        let mut slot = Slot {
            window: Window::of(2, Some(i64::MAX / 4)),
            ..Slot::default()
        };
        for stamp in 1..=(MAX_EARLIER_FRAMES as i64 + 2) {
            slot.keep(scene_at(stamp), stamp + 1);
        }
        assert_eq!(slot.earlier.len(), MAX_EARLIER_FRAMES);
        assert_eq!(slot.earlier[0].capture_time_us, 3);
        // Without a window nothing is kept.
        let mut slot = Slot::default();
        slot.keep(scene_at(1), 2);
        assert!(slot.earlier.is_empty());
    }
}
