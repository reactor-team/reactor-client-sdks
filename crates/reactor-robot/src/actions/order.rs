//! The order of a stepped robot's step results among the events of its
//! session, for the actions thread ([`super::delivery`]).
//!
//! A step's result reaches the actions thread through the step's own future,
//! after its events may have. With a tapped subscription, the tap notes, for
//! each event, how many step results the core had received ([`Marks`]), and
//! [`StepOrder`] hands those on before the event, and holds back one read
//! before an event it came after. What it hands on goes to a `complete`
//! callback: this module knows nothing of what a step's result does once it
//! is in order.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use futures::channel::mpsc::{self, UnboundedReceiver};
use reactor_core::events::ReactorEvent;
use reactor_core::state::ReactorStatus;

use super::{ActionsError, PolicyMessage};

/// How long the actions thread waits, before an event, for a step result
/// the core received before it: one whose step was dropped unread never
/// comes, and the thread goes on without it.
pub const STEP_RESULT_WAIT: Duration = Duration::from_millis(500);

/// A policy message as read, or why it was refused.
pub(super) type PolicyResult = Result<PolicyMessage, ActionsError>;

/// How a stepped step ended, handed to the actions thread for the capture
/// it was requested with.
pub(super) struct StepArrival {
    /// The result's place among those the core received, counted from 1
    /// ([`reactor_core::reactor::Reactor::step_results_received`] once it
    /// came); `None` for a step the model never answered, whose request
    /// failed before it left or was lost on the way, which the core never
    /// counted.
    pub(super) ordinal: Option<u64>,
    /// The stamp of the capture the step was requested with.
    pub(super) capture_time_us: i64,
    pub(super) outcome: StepOutcome,
}

/// What a stepped step ended with.
pub(super) enum StepOutcome {
    /// Its result, read as the policy's message, or why it was refused.
    Policy(PolicyResult),
    /// Its result held no actions.
    NoActions,
    /// Its request was refused, or its result never came.
    RequestFailed(String),
}

impl StepArrival {
    /// Whether it came no later than the `received`-th result the core
    /// received: one the core never counted is never later.
    fn within(&self, received: u64) -> bool {
        self.ordinal.is_none_or(|ordinal| ordinal <= received)
    }
}

/// What an ordered subscription's tap notes for the actions thread, on the
/// thread that dispatches each event.
#[derive(Default)]
pub(super) struct Marks {
    /// For each event dispatched and not read yet, in order, its mark.
    queue: Mutex<VecDeque<Mark>>,
    /// How many times the session was lost, as the events were dispatched.
    losses: AtomicU64,
}

/// Where an event fell among the step results and the losses of the session.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Mark {
    /// The step results the core had received when it was dispatched.
    received: u64,
    /// The losses of the session up to it, itself included.
    losses: u64,
}

/// Whether `event` leaves the session not ready: a loss.
fn is_loss(event: &ReactorEvent) -> bool {
    matches!(event, ReactorEvent::StatusChanged(status) if *status != ReactorStatus::Ready)
}

impl Marks {
    /// Notes `event`, dispatched once the core had received `received` step
    /// results. An event that leaves the session not ready counts a loss,
    /// so that nothing from before it plays after it, and calls `on_loss`
    /// here and now, without waiting for the actions thread to read it.
    pub(super) fn note(&self, event: &ReactorEvent, received: u64, on_loss: impl FnOnce()) {
        if is_loss(event) {
            self.losses.fetch_add(1, Ordering::SeqCst);
            on_loss();
        }
        let losses = self.losses.load(Ordering::SeqCst);
        self.queue
            .lock()
            .unwrap()
            .push_back(Mark { received, losses });
    }
}

/// The step results the actions thread handed on, against the marks the
/// tap noted for each event.
pub(super) struct StepOrder {
    /// What the tap notes; `None` without a tapped subscription, where step
    /// results are handed on as they are read.
    marks: Option<Arc<Marks>>,
    /// Every step result up to this ordinal was handed on or given up: one
    /// that comes later is dropped.
    through: u64,
    /// Step results read before an event they came after, oldest first,
    /// handed on once it was handled.
    held: VecDeque<StepArrival>,
    /// The losses of the session up to the newest event handled: while the
    /// tap counted more, a loss was dispatched and nothing is handed on.
    losses: u64,
    /// Whether the session is ready, as of the newest event handled: without
    /// a tap, a step's completion read while it is not is dropped, as the
    /// loss already ended the wait of its capture.
    ready: bool,
}

impl StepOrder {
    /// The order of the step results after the `through`-th, the events of a
    /// tapped subscription marked in `marks`, or with no tap.
    pub(super) fn new(marks: Option<Arc<Marks>>, through: u64) -> StepOrder {
        StepOrder {
            marks,
            through,
            held: VecDeque::new(),
            losses: 0,
            ready: false,
        }
    }

    /// Whether the events come from a tapped subscription.
    pub(super) fn tapped(&self) -> bool {
        self.marks.is_some()
    }

    /// Notes that the session is ready, as of the newest event handled.
    pub(super) fn ready(&mut self) {
        self.ready = true;
    }

    /// Notes that the session is not ready, as of the newest event handled.
    /// Returns whether it was: a loss of a session that was ready.
    pub(super) fn not_ready(&mut self) -> bool {
        std::mem::take(&mut self.ready)
    }

    /// Whether the session was lost since the newest event handled, as the
    /// tap counted: what came before the loss is not handed on.
    pub(super) fn lost(&self) -> bool {
        self.marks
            .as_ref()
            .is_some_and(|marks| marks.losses.load(Ordering::SeqCst) != self.losses)
    }

    /// Hands to `complete` the results held back for an event that was
    /// handled since.
    pub(super) fn take_held(&mut self, complete: &mut impl FnMut(StepArrival)) {
        while self.held.front().is_some_and(|arrival| self.due(arrival)) {
            let arrival = self.held.pop_front().unwrap();
            self.take_step(arrival, complete);
        }
    }

    /// Hands `arrival` to `complete` now if it came before every event
    /// dispatched and not read yet, and holds it back otherwise.
    pub(super) fn arrived(&mut self, arrival: StepArrival, complete: &mut impl FnMut(StepArrival)) {
        if self.held.is_empty() && self.due(&arrival) {
            self.take_step(arrival, complete);
        } else {
            self.held.push_back(arrival);
        }
    }

    /// Before `event`, just read, is handled: hands to `complete` the step
    /// results the core had received when it was dispatched, those held back
    /// first, then those still on their way in `steps`, waited for at most
    /// [`STEP_RESULT_WAIT`], or not at all for a loss. A newer result
    /// arriving first ends the wait, as results come in the order the core
    /// received them. Those still missing then are given up, and dropped if
    /// they come.
    pub(super) fn before_event(
        &mut self,
        event: &ReactorEvent,
        steps: &mut UnboundedReceiver<StepArrival>,
        complete: &mut impl FnMut(StepArrival),
    ) {
        let mark = self
            .marks
            .as_ref()
            .and_then(|marks| marks.queue.lock().unwrap().pop_front());
        let Some(mark) = mark else {
            return;
        };
        // A lost session stops at once: it waits for no result.
        let wait = if is_loss(event) {
            Duration::ZERO
        } else {
            STEP_RESULT_WAIT
        };
        self.take_steps_before(mark.received, wait, steps, complete);
        self.losses = mark.losses;
    }

    /// The mark of the oldest event dispatched and not read yet.
    fn next_mark(&self) -> Option<Mark> {
        self.marks.as_ref()?.queue.lock().unwrap().front().copied()
    }

    /// Whether `arrival` may be handed on now: it came before every event
    /// dispatched and not read yet.
    fn due(&self, arrival: &StepArrival) -> bool {
        self.next_mark()
            .is_none_or(|mark| arrival.within(mark.received))
    }

    /// [`StepOrder::before_event`], for an event dispatched once the core
    /// had received `received` step results.
    fn take_steps_before(
        &mut self,
        received: u64,
        wait: Duration,
        steps: &mut UnboundedReceiver<StepArrival>,
        complete: &mut impl FnMut(StepArrival),
    ) {
        while self
            .held
            .front()
            .is_some_and(|arrival| arrival.within(received))
        {
            let arrival = self.held.pop_front().unwrap();
            self.take_step(arrival, complete);
        }
        let deadline = Instant::now() + wait;
        while self.through < received && self.held.is_empty() {
            match steps.try_recv() {
                Ok(arrival) if arrival.within(received) => self.take_step(arrival, complete),
                // A newer one: those before it are not coming.
                Ok(arrival) => self.held.push_back(arrival),
                Err(mpsc::TryRecvError::Closed) => break,
                Err(mpsc::TryRecvError::Empty) if Instant::now() < deadline => {
                    // Received by the core, on its way through the step's future.
                    thread::sleep(Duration::from_millis(1));
                }
                Err(mpsc::TryRecvError::Empty) => break,
            }
        }
        if self.through < received {
            log::debug!(
                "gave up on step results {}..={received}: the core received them, the actions thread never did",
                self.through + 1
            );
            self.through = received;
        }
    }

    /// Hands how one step ended to `complete`, unless its result was given
    /// up on, or the session was lost since the newest event handled.
    fn take_step(&mut self, arrival: StepArrival, complete: &mut impl FnMut(StepArrival)) {
        match (&self.marks, arrival.ordinal) {
            (Some(_), Some(ordinal)) => {
                if ordinal <= self.through {
                    log::debug!(
                        "dropped step result {ordinal}: the event after it was handled without it"
                    );
                    return;
                }
                self.through = ordinal;
                if self.lost() {
                    log::debug!("dropped step result {ordinal}: the session was lost");
                    return;
                }
            }
            // Never counted: a loss since already ended the wait of its capture.
            (Some(_), None) if self.lost() => return,
            (Some(_), None) => {}
            // Without a tap, a completion read after the loss that followed it
            // is dropped, as a lost session never plays a chunk, and the loss
            // already ended the wait of its capture.
            (None, _) if !self.ready => {
                log::debug!("dropped a step's result read while the session was not ready");
                return;
            }
            (None, _) => {}
        }
        complete(arrival);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The result of the step of the capture stamped `stamp`, the
    /// `ordinal`-th the core received.
    fn result(ordinal: u64, stamp: i64) -> StepArrival {
        StepArrival {
            ordinal: Some(ordinal),
            capture_time_us: stamp,
            outcome: StepOutcome::NoActions,
        }
    }

    fn message() -> ReactorEvent {
        ReactorEvent::Message(serde_json::json!({"type": "actions", "data": {}}))
    }

    fn status(status: ReactorStatus) -> ReactorEvent {
        ReactorEvent::StatusChanged(status)
    }

    /// An order on a tapped subscription, with the tap's marks.
    fn tapped() -> (StepOrder, Arc<Marks>) {
        let marks = Arc::new(Marks::default());
        (StepOrder::new(Some(Arc::clone(&marks)), 0), marks)
    }

    /// What `complete` was handed, by capture stamp, in order.
    #[derive(Default)]
    struct Completed(Vec<i64>);

    impl Completed {
        fn take(&mut self) -> impl FnMut(StepArrival) + '_ {
            |arrival| self.0.push(arrival.capture_time_us)
        }
    }

    #[test]
    fn a_result_the_core_received_before_an_event_is_taken_before_it() {
        let (mut order, marks) = tapped();
        let (tx, mut steps) = mpsc::unbounded();
        marks.note(&message(), 1, || {});
        // The result reaches the thread through its step's future only later.
        let late = thread::spawn(move || {
            thread::sleep(Duration::from_millis(30));
            tx.unbounded_send(result(1, 7)).unwrap();
            tx
        });
        let mut completed = Completed::default();
        let started = Instant::now();
        order.before_event(&message(), &mut steps, &mut completed.take());
        assert_eq!(completed.0, [7]);
        assert!(started.elapsed() < STEP_RESULT_WAIT);
        let _tx = late.join().unwrap();
    }

    #[test]
    fn a_result_read_before_an_event_it_came_after_waits_for_that_event() {
        let (mut order, marks) = tapped();
        let (_tx, mut steps) = mpsc::unbounded();
        // The tap noted an event with no result before it; the core's first
        // result came after it, and is read before the event.
        marks.note(&message(), 0, || {});
        let mut completed = Completed::default();
        order.arrived(result(1, 7), &mut completed.take());
        assert!(completed.0.is_empty(), "held back for the event");

        order.before_event(&message(), &mut steps, &mut completed.take());
        assert!(completed.0.is_empty(), "it came after the event");
        order.take_held(&mut completed.take());
        assert_eq!(completed.0, [7]);
    }

    #[test]
    fn a_result_that_never_comes_holds_an_event_only_so_long_and_is_dropped_late() {
        let (mut order, marks) = tapped();
        let (_tx, mut steps) = mpsc::unbounded();
        marks.note(&message(), 1, || {});
        let mut completed = Completed::default();
        let started = Instant::now();
        order.before_event(&message(), &mut steps, &mut completed.take());
        assert!(started.elapsed() >= STEP_RESULT_WAIT);
        assert!(completed.0.is_empty());

        // Given up on: dropped once it comes. A newer result is taken.
        order.arrived(result(1, 7), &mut completed.take());
        order.arrived(result(2, 8), &mut completed.take());
        assert_eq!(completed.0, [8]);
    }

    #[test]
    fn a_newer_result_ends_the_wait_for_an_older_one() {
        let (mut order, marks) = tapped();
        let (tx, mut steps) = mpsc::unbounded();
        // Result 1 never comes; result 2, which came after the event, does.
        marks.note(&message(), 1, || {});
        tx.unbounded_send(result(2, 8)).unwrap();
        let mut completed = Completed::default();
        let started = Instant::now();
        order.before_event(&message(), &mut steps, &mut completed.take());
        assert!(started.elapsed() < STEP_RESULT_WAIT);
        assert!(completed.0.is_empty(), "it came after the event");
        order.take_held(&mut completed.take());
        assert_eq!(completed.0, [8]);
    }

    #[test]
    fn a_loss_is_noted_at_once_and_drops_the_results_from_before_it() {
        let (mut order, marks) = tapped();
        let (_tx, mut steps) = mpsc::unbounded();
        let mut completed = Completed::default();
        marks.note(&status(ReactorStatus::Ready), 0, || {});
        order.before_event(
            &status(ReactorStatus::Ready),
            &mut steps,
            &mut completed.take(),
        );

        let mut stopped = false;
        marks.note(&status(ReactorStatus::Disconnected), 1, || stopped = true);
        assert!(stopped, "on_loss runs as the loss is noted");
        assert!(order.lost());
        // The result the core received before the loss is read after it.
        order.arrived(result(1, 7), &mut completed.take());
        let started = Instant::now();
        order.before_event(
            &status(ReactorStatus::Disconnected),
            &mut steps,
            &mut completed.take(),
        );
        assert!(
            started.elapsed() < STEP_RESULT_WAIT,
            "a loss waits for nothing"
        );
        assert!(completed.0.is_empty());
        assert!(!order.lost());

        // After the loss, results are taken again.
        order.arrived(result(2, 8), &mut completed.take());
        assert_eq!(completed.0, [8]);
    }

    #[test]
    fn without_a_tap_a_result_is_taken_only_while_the_session_is_ready() {
        let mut order = StepOrder::new(None, 0);
        let mut completed = Completed::default();
        order.arrived(result(1, 7), &mut completed.take());
        order.ready();
        order.arrived(result(2, 8), &mut completed.take());
        assert!(order.not_ready());
        order.arrived(result(3, 9), &mut completed.take());
        assert_eq!(completed.0, [8]);
    }
}
