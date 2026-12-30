//! Sending a [`Capture`] in stepped mode: one step request per capture, at
//! most one step in flight, and a slot of one for the capture that waits.
//!
//! In a stepped session the model runs its policy once per step request, on
//! the capture the request carries: its frames, stamped with the capture's
//! `capture_time_us`, and its state as the request's `observe` call
//! ([`observe_command`]). Nothing arrives between requests, so the model has
//! nothing to synchronize: what it steps on is exactly what the robot sent.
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
//! [`Stepper::set_history`]), builds that window from the frames and the
//! states the requests carry. A request with only its capture's would leave
//! the instants between two steps to be filled by repeating those nearest
//! them. So, with a history above 1, a capture replaced in the slot keeps its
//! frames and its state, and the next step's request carries, with its
//! capture's, those nearest the instants of the window that fall since the
//! last request ([`Earlier`]): at most `history - 1` per camera and as many
//! states, and none the model already holds a nearer one for, the capture's
//! own or the last request's. A camera missing from the capture takes them
//! too, with the capture's stamp as its newest instant, and so does the state.
//! The request sends all its frames in stamp order ([`request_frames`]), and
//! its states too, each as an `observe` call. A step refused before anything
//! was sent leaves what is kept, and what the model holds, as they were, for
//! the next request. With a history of 1, or no period, a replaced capture is
//! dropped whole, as before.
//!
//! A step's result answers its capture: its data holds the fields of the
//! `actions` message every other connection receives for the step, and
//! [`deliver_step_actions`] hands them to the robot's actions thread, so the
//! robot gets the same [`Actions`](crate::Actions) as in a streamed session,
//! through the same callback and pending captures.

use std::collections::{BTreeSet, HashMap};
use std::future::poll_fn;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{Poll, Waker};

use futures::future::BoxFuture;
use reactor_core::error::CoreError;
use reactor_core::reactor::Reactor;
use reactor_core::step::{StepCommand, StepOutput};
use serde_json::Value;

use crate::actions::StepActions;
use crate::capture::{Capture, CapturedFrame};
use crate::send::{to_bgra, StateLayout, OBSERVE};

/// The state of a capture replaced in the slot, and its stamp.
#[derive(Debug, Clone, PartialEq)]
pub struct EarlierState {
    /// The stamp of the capture the state was set on.
    pub capture_time_us: i64,
    /// The state, a JSON object.
    pub state: Value,
}

/// What a step request carries of the captures replaced in the slot since the
/// last request, for the model's history window: empty with a history of 1.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Earlier {
    /// Their frames, oldest first, each older than the capture's frame of its
    /// camera, or than the capture's stamp for a camera the capture has no
    /// frame of.
    pub frames: Vec<CapturedFrame>,
    /// Their states, oldest first, each older than the capture.
    pub states: Vec<EarlierState>,
}

/// Where a [`Stepper`] sends each capture: the step requests of a stepped
/// session.
pub trait StepSink: Send + Sync + 'static {
    /// Sends the step request of `capture`, and returns the future of the
    /// step's result, or why the step was refused before anything was sent.
    ///
    /// The frames of `earlier` go out with the capture's, all in stamp order
    /// ([`request_frames`]), and its states before the capture's.
    ///
    /// Everything up to the request going out happens before this returns,
    /// on the caller's thread: the frames, then the request. Only the wait
    /// for the result is left to the future.
    fn step(&self, capture: Capture, earlier: &Earlier) -> StepAttempt;
}

/// What [`StepSink::step`] did with a step.
pub enum StepAttempt {
    /// The step was refused before any of its frames or its request was
    /// sent: the model holds nothing more than before it.
    Refused(CoreError),
    /// The step's frames went out, and its request with them unless the
    /// future says otherwise: the future of the step's result.
    Sent(BoxFuture<'static, Result<StepOutput, CoreError>>),
}

/// The frames a step request sends: `earlier`, then the capture's own, sorted
/// by `capture_time_us` with ties kept in that order, so the whole request is
/// in stamp order even when frames were stamped by their camera
/// ([`Capture::frame_at`]) in another order than they were added.
pub fn request_frames<'a>(
    capture: &'a Capture,
    earlier: &'a [CapturedFrame],
) -> Vec<&'a CapturedFrame> {
    let mut frames: Vec<&CapturedFrame> = earlier.iter().chain(capture.frames()).collect();
    frames.sort_by_key(|frame| frame.capture_time_us);
    frames
}

/// The most frames, and the most states, a [`Stepper`] keeps from the captures
/// replaced in its slot since the last request, for the model's history. Past
/// it, the oldest is dropped.
pub const MAX_EARLIER_FRAMES: usize = 256;

/// The `observe` call the state of a capture stamped `capture_time_us` goes as
/// in a step request, in the model's `layout`.
pub fn observe_command(layout: StateLayout, capture_time_us: i64, state: Value) -> StepCommand {
    StepCommand::new(OBSERVE, layout.data(capture_time_us, state))
}

/// The `observe` calls of the step request of `capture`: one per state of
/// `earlier`, oldest first, then the capture's own, if it has one.
fn observe_commands(layout: StateLayout, capture: &Capture, earlier: &Earlier) -> Vec<StepCommand> {
    let own = capture
        .captured_state()
        .map(|state| (capture.capture_time_us(), state));
    earlier
        .states
        .iter()
        .map(|earlier| (earlier.capture_time_us, &earlier.state))
        .chain(own)
        .map(|(stamp, state)| observe_command(layout, stamp, state.clone()))
        .collect()
}

/// The steps of a robot's session: where its [`Stepper`] sends each capture.
pub(crate) struct SessionSteps {
    pub(crate) reactor: Arc<Reactor>,
    /// The layout of the model connected now, set before any capture is sent
    /// to it.
    pub(crate) layout: Arc<Mutex<StateLayout>>,
}

impl StepSink for SessionSteps {
    /// Checks the step first, so a step the core refuses (a session that is
    /// not a ready stepped one) leaves no frame behind and is
    /// [`StepAttempt::Refused`]; then pushes the request's frames in stamp
    /// order ([`request_frames`]), each stamped with its `capture_time_us` as
    /// the frame's own capture time, and begins the step with one `observe`
    /// call per state, the capture's last, so the frames go out ahead of the
    /// request.
    fn step(&self, capture: Capture, earlier: &Earlier) -> StepAttempt {
        let layout = *self.layout.lock().unwrap();
        let commands = observe_commands(layout, &capture, earlier);
        if let Err(error) = self.reactor.check_step(&Value::Null, &commands) {
            return StepAttempt::Refused(error);
        }
        let mut bgra = Vec::new();
        for frame in request_frames(&capture, &earlier.frames) {
            to_bgra(frame, &mut bgra);
            self.reactor.push_video_frame_with_metadata_at(
                &frame.track,
                &bgra,
                frame.width,
                frame.height,
                &[],
                frame.capture_time_us,
            );
        }
        let request = self.reactor.begin_step(Value::Null, commands);
        let reactor = Arc::clone(&self.reactor);
        StepAttempt::Sent(Box::pin(async move { reactor.send_step(request?).await }))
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
    /// Frames of captures replaced in the slot that a later request sent
    /// with its capture's, for the model's history; a request refused before
    /// it sent anything counts none. Always 0 with a history of 1.
    pub earlier_frames: u64,
}

/// Tells, step after step, whether the core received a result for the step
/// that just ended, from its running count of results.
#[derive(Debug)]
struct Answers {
    received: u64,
}

impl Answers {
    fn new(received: u64) -> Self {
        Self { received }
    }

    /// Whether the count moved since the step before, now that it reads `now`.
    fn next(&mut self, now: u64) -> bool {
        let answered = now > self.received;
        self.received = now;
        answered
    }
}

/// What is called with each step's outcome, on the task that drives the
/// steps: the stamp of its capture, and its result.
pub type StepDone = Box<dyn FnMut(i64, Result<StepOutput, CoreError>) + Send>;

/// The [`StepDone`] of a robot: hands the actions in each step's result to
/// `actions`, which delivers them as an `actions` message of a streamed
/// session ([`PolicyMessage::from_step`](crate::PolicyMessage::from_step)),
/// and logs a step that did not run or whose result never came and tells
/// `actions` of it, which ends the wait of its capture. A failed step the
/// model answered is told as counted, as the core counted its result;
/// `reactor`, the robot's core client, tells it apart from one refused
/// before it left.
pub fn deliver_step_actions(actions: StepActions, reactor: Arc<Reactor>) -> StepDone {
    // At most one step runs at a time, so the results the core received
    // since the step before are this step's: one when the model answered it,
    // refused or failed included, none when it was refused here before it
    // left or lost on the way.
    let mut answers = Answers::new(reactor.step_results_received());
    Box::new(move |capture_time_us, outcome| {
        // Read once the step ended: the count includes its result, if one
        // came, which is that result's place among the core's.
        let received = reactor.step_results_received();
        let answered = answers.next(received);
        match outcome {
            Ok(output) => {
                log::debug!(
                    "step {} of capture {capture_time_us} us took {:.3} s",
                    output.step,
                    output.elapsed
                );
                actions.deliver(received, capture_time_us, &output);
            }
            Err(error) => {
                log::warn!("the step of capture {capture_time_us} us failed: {error}");
                actions.fail(answered.then_some(received), capture_time_us, &error);
            }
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
    /// The frames and the states of the captures replaced since the last
    /// request, while `window` is set, oldest first.
    earlier: Earlier,
    /// The newest a request carried: what the model already holds.
    last_sent: Sent,
    /// How many times the slot was cleared: what was taken before a clear is
    /// not put back after it, and what a request sent before it is not
    /// what the model holds after it.
    clears: u64,
}

/// The stamps of the newest frame, by camera, and of the newest state that
/// requests carried.
#[derive(Default)]
struct Sent {
    frames: HashMap<String, i64>,
    state: Option<i64>,
}

impl Sent {
    /// What the request of `capture` with `earlier` carries.
    fn by(capture: &Capture, earlier: &Earlier) -> Self {
        let mut frames: HashMap<String, i64> = HashMap::new();
        for frame in request_frames(capture, &earlier.frames) {
            let newest = frames.entry(frame.track.clone()).or_insert(i64::MIN);
            *newest = (*newest).max(frame.capture_time_us);
        }
        let own = capture.captured_state().map(|_| capture.capture_time_us());
        let state = own.or(earlier.states.last().map(|s| s.capture_time_us));
        Self { frames, state }
    }

    /// Takes in `newer`, what a later request carried.
    fn extend(&mut self, newer: Sent) {
        self.frames.extend(newer.frames);
        self.state = newer.state.or(self.state);
    }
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

    /// How far back from the newest capture a kept frame or state may be: one
    /// period past the oldest instant of the window.
    fn span_us(self) -> i64 {
        (self.extra as i64 + 1).saturating_mul(self.period_us)
    }

    /// Splits `kept` into what the request of `capture` carries with its own
    /// frames and state, and the rest.
    ///
    /// Each camera of the capture or of `kept` is picked from on its own, and
    /// so is the state ([`Window::nearest`]). The newest instant is the stamp
    /// of the capture's frame of the camera, or the capture's own stamp for the
    /// state and for a camera it has no frame of.
    fn pick(self, kept: Earlier, capture: &Capture, last_sent: &Sent) -> (Earlier, Earlier) {
        let mut frames = vec![false; kept.frames.len()];
        let tracks: BTreeSet<&str> = capture
            .frames()
            .iter()
            .chain(&kept.frames)
            .map(|f| f.track.as_str())
            .collect();
        for track in tracks {
            let own = capture
                .frames()
                .iter()
                .find(|f| f.track == track)
                .map(|f| f.capture_time_us);
            let candidates = kept.frames.iter().enumerate();
            let stamps: Vec<(usize, i64)> = candidates
                .filter(|(_, f)| f.track == track)
                .map(|(i, f)| (i, f.capture_time_us))
                .collect();
            let newest_us = own.unwrap_or(capture.capture_time_us());
            let held = last_sent.frames.get(track).copied();
            for i in self.nearest(&stamps, newest_us, own, held) {
                frames[i] = true;
            }
        }
        let mut states = vec![false; kept.states.len()];
        let candidates = kept.states.iter().enumerate();
        let stamps: Vec<(usize, i64)> = candidates.map(|(i, s)| (i, s.capture_time_us)).collect();
        let newest_us = capture.capture_time_us();
        let own = capture.captured_state().map(|_| newest_us);
        for i in self.nearest(&stamps, newest_us, own, last_sent.state) {
            states[i] = true;
        }
        let (carried_frames, passed_frames) = split(kept.frames, frames);
        let (carried_states, passed_states) = split(kept.states, states);
        (
            Earlier {
                frames: carried_frames,
                states: carried_states,
            },
            Earlier {
                frames: passed_frames,
                states: passed_states,
            },
        )
    }

    /// Which of `stamps`, the kept items of one camera or of the state, a
    /// request carries, by their place.
    ///
    /// Each instant of the window before `newest_us`, `k` periods earlier,
    /// takes the item nearest it, older than `newest_us` and newer than `held`,
    /// the last one sent; it is carried only if it is nearer the instant than
    /// both `own`, the capture's, and `held`, which the model already holds. An
    /// item nearest several instants comes up more than once.
    fn nearest(
        self,
        stamps: &[(usize, i64)],
        newest_us: i64,
        own: Option<i64>,
        held: Option<i64>,
    ) -> Vec<usize> {
        let candidates: Vec<(usize, i64)> = stamps
            .iter()
            .copied()
            .filter(|&(_, stamp)| stamp < newest_us && held.is_none_or(|h| stamp > h))
            .collect();
        (1..=self.extra)
            .filter_map(|k| {
                let instant = newest_us.saturating_sub((k as i64).saturating_mul(self.period_us));
                let distance = |stamp: i64| stamp.abs_diff(instant);
                let (at, stamp) = candidates
                    .iter()
                    .copied()
                    .min_by_key(|&(_, stamp)| distance(stamp))?;
                let nearer =
                    |other: Option<i64>| other.is_none_or(|o| distance(stamp) < distance(o));
                (nearer(own) && nearer(held)).then_some(at)
            })
            .collect()
    }
}

/// Splits `items` into those flagged in `chosen` and the rest, in order.
fn split<T>(items: Vec<T>, chosen: Vec<bool>) -> (Vec<T>, Vec<T>) {
    let (mut taken, mut rest) = (Vec::new(), Vec::new());
    for (item, chosen) in items.into_iter().zip(chosen) {
        if chosen { &mut taken } else { &mut rest }.push(item);
    }
    (taken, rest)
}

/// Puts `items` among `kept`, in the order of their `stamp`, after any kept
/// with the same one, and drops the oldest past [`MAX_EARLIER_FRAMES`].
fn insert<T>(kept: &mut Vec<T>, items: impl IntoIterator<Item = T>, stamp: impl Fn(&T) -> i64) {
    for item in items {
        let at = kept.partition_point(|k| stamp(k) <= stamp(&item));
        kept.insert(at, item);
    }
    let over = kept.len().saturating_sub(MAX_EARLIER_FRAMES);
    kept.drain(..over);
}

impl Slot {
    /// Keeps the frames and the state of `replaced`, a capture dropped from the
    /// slot for one stamped `newest_us`, while the window is set: in stamp
    /// order, within the window's span and [`MAX_EARLIER_FRAMES`].
    fn keep(&mut self, replaced: Capture, newest_us: i64) {
        let Some(window) = self.window else {
            return;
        };
        let capture_time_us = replaced.capture_time_us();
        let (frames, state) = replaced.into_parts();
        let states = state.map(|state| EarlierState {
            capture_time_us,
            state,
        });
        self.put(Earlier {
            frames,
            states: states.into_iter().collect(),
        });
        let oldest_us = newest_us.saturating_sub(window.span_us());
        let Earlier { frames, states } = &mut self.earlier;
        frames.retain(|f| f.capture_time_us >= oldest_us);
        states.retain(|s| s.capture_time_us >= oldest_us);
    }

    /// Puts `earlier` among what is kept.
    fn put(&mut self, earlier: Earlier) {
        insert(&mut self.earlier.frames, earlier.frames, |f| {
            f.capture_time_us
        });
        insert(&mut self.earlier.states, earlier.states, |s| {
            s.capture_time_us
        });
    }
}

/// A capture taken from the slot for its step, with what its request carries
/// for the model's history, and the rest of what was kept.
struct Taken {
    capture: Capture,
    /// What the request carries of it.
    earlier: Earlier,
    /// What it does not.
    passed: Earlier,
    /// [`Slot::clears`] when the capture was taken.
    clears: u64,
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
    /// keeps its frames and its state for the next request, which carries
    /// those nearest the instants of the window ([`stepped`](crate::stepped)).
    /// Otherwise, the default, a replaced capture is dropped whole, and
    /// anything kept is dropped now.
    pub fn set_history(&self, history: usize, period_us: Option<i64>) {
        let mut slot = self.shared.slot.lock().unwrap();
        slot.window = Window::of(history, period_us);
        if slot.window.is_none() {
            slot.earlier = Earlier::default();
        }
    }

    /// Puts `capture` in the slot, without waiting, and returns where it
    /// went.
    ///
    /// The slot holds one capture: one already there, not started yet, is
    /// replaced and dropped, and counted in [`StepStats::replaced`]; with a
    /// history set ([`Stepper::set_history`]) its frames and its state are
    /// kept for the next request. The capture starts a step once the step in
    /// flight, if any, ended.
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
    /// and returns its stamp, with what was kept for the next request, which
    /// carries what was captured since then only. The step in flight is left
    /// to end on its own.
    pub fn clear(&self) -> Option<i64> {
        let mut slot = self.shared.slot.lock().unwrap();
        slot.earlier = Earlier::default();
        slot.last_sent = Sent::default();
        slot.clears += 1;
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
        slot.earlier = Earlier::default();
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
    /// The capture leaves the slot as its step starts, with what was kept for
    /// the model's history that its request carries, so the slot is free
    /// again for the one after it while the step runs. A step the sink refused
    /// before sending anything puts back what it took of the history, for the
    /// next request. A step that fails does not stop the
    /// steps: the next capture starts the next step all the same.
    pub async fn drive(self, sink: &dyn StepSink, mut done: StepDone) {
        while let Some(taken) = self.next().await {
            let Taken {
                capture,
                earlier,
                passed,
                clears,
            } = taken;
            let capture_time_us = capture.capture_time_us();
            self.shared.started.fetch_add(1, Ordering::Relaxed);
            let sent = Sent::by(&capture, &earlier);
            let attempt = sink.step(capture, &earlier);
            {
                let mut slot = self.shared.slot.lock().unwrap();
                // A clear since the capture was taken started over: nothing
                // from before it is kept, nor held by the model.
                let cleared = slot.clears != clears;
                match &attempt {
                    StepAttempt::Refused(_) if !cleared && slot.window.is_some() => {
                        slot.put(earlier);
                        slot.put(passed);
                    }
                    StepAttempt::Refused(_) => {}
                    StepAttempt::Sent(_) => {
                        self.shared
                            .earlier_frames
                            .fetch_add(earlier.frames.len() as u64, Ordering::Relaxed);
                        if !cleared {
                            slot.last_sent.extend(sent);
                        }
                    }
                }
            }
            let outcome = match attempt {
                StepAttempt::Refused(error) => Err(error),
                StepAttempt::Sent(result) => result.await,
            };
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

    /// Waits for a capture in the slot, takes it with what was kept for its
    /// request, and marks its step in flight; `None` once the stepper is
    /// dropped.
    async fn next(&self) -> Option<Taken> {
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
                    let (earlier, passed) = match slot.window {
                        Some(window) => window.pick(kept, &capture, &slot.last_sent),
                        None => (Earlier::default(), kept),
                    };
                    Poll::Ready(Some(Taken {
                        capture,
                        earlier,
                        passed,
                        clears: slot.clears,
                    }))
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
    use serde_json::json;

    #[test]
    fn a_step_is_answered_only_when_the_core_counted_a_result_for_it() {
        let mut answers = Answers::new(3);
        assert!(answers.next(4), "the model answered it");
        assert!(
            !answers.next(4),
            "refused here before it left: nothing counted"
        );
        assert!(answers.next(5));
    }

    #[test]
    fn a_window_looks_back_no_further_than_the_frames_kept() {
        let window = Window::of(usize::MAX, Some(10_000)).unwrap();
        assert_eq!(window.extra, MAX_EARLIER_FRAMES);
        assert_eq!(Window::of(3, Some(10_000)).unwrap().extra, 2);
        assert_eq!(Window::of(1, Some(10_000)), None);
    }

    #[test]
    fn the_state_goes_as_an_observe_call_with_the_capture_stamp() {
        let command = observe_command(StateLayout::Object, 42, json!({"q": [1.0, 2.0]}));
        assert_eq!(command.command, "observe");
        assert_eq!(
            command.data,
            json!({"capture_time_us": 42, "state": {"q": [1.0, 2.0]}})
        );
        let command = observe_command(StateLayout::Fields, 42, json!({"q": [1.0, 2.0]}));
        assert_eq!(
            command.data,
            json!({"capture_time_us": 42, "q": [1.0, 2.0]})
        );
    }

    #[test]
    fn the_earlier_states_are_observed_before_the_captures_own() {
        let earlier = Earlier {
            frames: Vec::new(),
            states: [10, 20]
                .map(|stamp| EarlierState {
                    capture_time_us: stamp,
                    state: json!({"stamp": stamp}),
                })
                .into(),
        };
        let data = |capture: &Capture| -> Vec<Value> {
            observe_commands(StateLayout::Fields, capture, &earlier)
                .into_iter()
                .map(|command| command.data)
                .collect()
        };
        let observed = |stamp: i64| json!({"capture_time_us": stamp, "stamp": stamp});
        assert_eq!(data(&scene_at(30)), [10, 20, 30].map(observed));
        // A capture with no state sends the earlier ones only.
        assert_eq!(data(&Capture::at(30).unwrap()), [10, 20].map(observed));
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

    /// The frames of `earlier` that `window` picks for `capture`.
    fn picked(
        window: Window,
        earlier: &[CapturedFrame],
        capture: &Capture,
        last_sent: &HashMap<String, i64>,
    ) -> Vec<CapturedFrame> {
        let kept = Earlier {
            frames: earlier.to_vec(),
            states: Vec::new(),
        };
        let last_sent = Sent {
            frames: last_sent.clone(),
            state: None,
        };
        window.pick(kept, capture, &last_sent).0.frames
    }

    fn scene_at(stamp: i64) -> Capture {
        let mut capture = Capture::at(stamp).unwrap();
        capture
            .frame("scene", crate::capture::Image::rgb8(1, 1, &[0, 0, 0]))
            .unwrap();
        capture.state(json!({"stamp": stamp})).unwrap();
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
        let picked = picked(window, &earlier, &scene_at(400), &HashMap::new());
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
        let picked = picked(window, &earlier, &scene_at(400), &last_sent);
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
            stamps(&slot.earlier.frames),
            [("scene".into(), 120), ("scene".into(), 150)]
        );
        let mut slot = Slot {
            window: Window::of(2, Some(i64::MAX / 4)),
            ..Slot::default()
        };
        for stamp in 1..=(MAX_EARLIER_FRAMES as i64 + 2) {
            slot.keep(scene_at(stamp), stamp + 1);
        }
        assert_eq!(slot.earlier.frames.len(), MAX_EARLIER_FRAMES);
        assert_eq!(slot.earlier.frames[0].capture_time_us, 3);
        assert_eq!(slot.earlier.states.len(), MAX_EARLIER_FRAMES);
        assert_eq!(slot.earlier.states[0].capture_time_us, 3);
        // Without a window nothing is kept.
        let mut slot = Slot::default();
        slot.keep(scene_at(1), 2);
        assert_eq!(slot.earlier, Earlier::default());
    }
}
