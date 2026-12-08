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
//! A step's result answers its capture: its data holds the fields of the
//! `actions` message every other connection receives for the step, and
//! [`deliver_step_actions`] hands them to the robot's actions thread, so the
//! robot gets the same [`Actions`](crate::Actions) as in a streamed session,
//! through the same callback and pending captures.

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
use crate::capture::Capture;
use crate::send::{to_bgra, OBSERVE};

/// Where a [`Stepper`] sends each capture: the step requests of a stepped
/// session.
pub trait StepSink: Send + Sync + 'static {
    /// Sends the step request of `capture`, and returns the future of the
    /// step's result.
    ///
    /// Everything up to the request going out happens before this returns,
    /// on the caller's thread: the capture's frames, then its request. Only
    /// the wait for the result is left to the future.
    fn step(&self, capture: Capture) -> BoxFuture<'static, Result<StepOutput, CoreError>>;
}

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
    /// not a ready stepped one) leaves no frame behind; then pushes each
    /// frame, stamped with its `capture_time_us` as the frame's own capture
    /// time, and begins the step with the `observe` call, so the frames go
    /// out ahead of the request.
    fn step(&self, capture: Capture) -> BoxFuture<'static, Result<StepOutput, CoreError>> {
        let capture_time_us = capture.capture_time_us();
        let (frames, state) = capture.into_parts();
        let commands: Vec<StepCommand> = observe_command(capture_time_us, state)
            .into_iter()
            .collect();
        if let Err(error) = self.check_step(&Value::Null, &commands) {
            return Box::pin(ready(Err(error)));
        }
        let mut bgra = Vec::new();
        for frame in &frames {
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

    /// Puts `capture` in the slot, without waiting, and returns where it
    /// went.
    ///
    /// The slot holds one capture: one already there, not started yet, is
    /// replaced and dropped, and counted in [`StepStats::replaced`]. The
    /// capture starts a step once the step in flight, if any, ended.
    pub fn submit(&self, capture: Capture) -> Slotted {
        let shared = &self.shared;
        shared.submitted.fetch_add(1, Ordering::Relaxed);
        let mut slot = shared.slot.lock().unwrap();
        let replaced = slot.waiting.replace(capture);
        let slotted = match replaced {
            Some(old) => {
                shared.replaced.fetch_add(1, Ordering::Relaxed);
                Slotted::Replaced {
                    replaced_capture_time_us: old.capture_time_us(),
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
    /// and returns its stamp. The step in flight is left to end on its own.
    pub fn clear(&self) -> Option<i64> {
        let dropped = self.shared.slot.lock().unwrap().waiting.take();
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
        }
    }
}

impl Drop for Stepper {
    fn drop(&mut self) {
        let mut slot = self.shared.slot.lock().unwrap();
        slot.closed = true;
        slot.waiting = None;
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
    /// The capture leaves the slot as its step starts, so the slot is free
    /// again for the one after it while the step runs. A step that fails does
    /// not stop the steps: the next capture starts the next step all the
    /// same.
    pub async fn drive(self, sink: &dyn StepSink, mut done: StepDone) {
        while let Some(capture) = self.next().await {
            let capture_time_us = capture.capture_time_us();
            self.shared.started.fetch_add(1, Ordering::Relaxed);
            let outcome = sink.step(capture).await;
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

    /// Waits for a capture in the slot, takes it and marks its step in
    /// flight; `None` once the stepper is dropped.
    async fn next(&self) -> Option<Capture> {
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
                    Poll::Ready(Some(capture))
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
}
