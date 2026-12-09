//! The one thread that hands a robot its actions, in the order they arrived:
//! from the session's `actions` messages, or from each stepped step's result.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::thread;

use futures::channel::mpsc::{self, UnboundedReceiver, UnboundedSender};
use futures::executor::block_on;
use futures::future::Either;
use futures::{future, StreamExt};
use reactor_core::error::CoreError;
use reactor_core::events::ReactorEvent;
use reactor_core::reactor::Reactor;
use reactor_core::state::ReactorStatus;
use reactor_core::step::StepOutput;

use super::{Actions, ActionsError, PolicyMessage};
use crate::episode::{EpisodeMessage, EpisodeState, EpisodeTracker};
use crate::hold::{policy_disabled, HoldMonitor, HoldReason};
use crate::pending::{PendingCaptures, PendingError};

/// The callback actions are handed to.
pub type ActionsCallback = Arc<dyn Fn(Actions) + Send + Sync + 'static>;

/// Hands the actions of a robot's session to its callback, on one thread.
///
/// The thread reads the core client's events in order, parses each `actions`
/// message and calls the callback with it, so calls follow the order the
/// messages arrived and never overlap. A malformed `actions` message and every
/// `actions_failed` are logged and not handed on. Each episode boundary is
/// told to the episode tracker as it comes, and actions the tracker does not
/// admit, of an episode that ended or of one before the running one, are
/// dropped; those it admits are counted as steps of their episode. Each
/// message also answers the captures sent with
/// [`Robot::send`](crate::Robot::send) that wait for it, before the callback
/// runs, and the session ending ends every capture still waiting.
///
/// Every chunk handed on ends the robot's hold, before the callback runs;
/// an `actions_failed`, the session leaving ready after it was, the running
/// episode's end and a `robot_status` with the policy off each start one
/// ([`hold`](crate::hold)). A callback that panics is logged and delivery
/// goes on with the next message. The thread ends when the core client is
/// dropped.
///
/// The actions of a stepped step, read from its result and handed in through
/// [`ActionsDelivery::step_actions`], are delivered in turn with the events,
/// under the same rules.
pub struct ActionsDelivery {
    callback: Arc<Mutex<Option<ActionsCallback>>>,
    player: Arc<Mutex<Player>>,
    stop_player: Arc<Mutex<Option<StopCallback>>>,
    newest_step: Arc<Mutex<Option<u64>>>,
    episodes: Arc<EpisodeTracker>,
    pending: Arc<PendingCaptures>,
    steps: StepActions,
}

/// Hands the results of a stepped robot's steps to its actions thread, which
/// delivers the actions each one holds as it does an `actions` message.
#[derive(Clone)]
pub struct StepActions {
    sender: UnboundedSender<StepArrival>,
}

/// A policy message as read, or why it was refused.
type PolicyResult = Result<PolicyMessage, ActionsError>;

/// How a stepped step ended, handed to the actions thread for the capture
/// it was requested with.
struct StepArrival {
    /// The result's place among those the core received, counted from 1
    /// ([`Reactor::step_results_received`] once it came); `None` for a step
    /// the model never answered, whose request failed before it left or was
    /// lost on the way, which the core never counted.
    ordinal: Option<u64>,
    /// The stamp of the capture the step was requested with.
    capture_time_us: i64,
    outcome: StepOutcome,
}

/// What a stepped step ended with.
enum StepOutcome {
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

impl StepActions {
    /// Reads the result of the step requested with the capture stamped
    /// `capture_time_us` ([`PolicyMessage::from_step`]), the `ordinal`-th
    /// the core received, and hands what it holds to the actions thread: its
    /// actions or its failure, or, for a result with none or with actions
    /// refused, that the capture gets none. Once the thread ended, with its
    /// core client, nothing is handed on.
    pub fn deliver(&self, ordinal: u64, capture_time_us: i64, output: &StepOutput) {
        let outcome = match PolicyMessage::from_step(capture_time_us, output) {
            Some(policy) => StepOutcome::Policy(policy),
            None => StepOutcome::NoActions,
        };
        self.send(Some(ordinal), capture_time_us, outcome);
    }

    /// Tells the actions thread that the step requested with the capture
    /// stamped `capture_time_us` failed with `error`, so the capture gets no
    /// actions: refused or failed by the model, its result the `ordinal`-th
    /// the core received; or, with no `ordinal`, refused before it left or
    /// lost before its result came.
    pub fn fail(&self, ordinal: Option<u64>, capture_time_us: i64, error: &CoreError) {
        self.send(
            ordinal,
            capture_time_us,
            StepOutcome::RequestFailed(error.to_string()),
        );
    }

    fn send(&self, ordinal: Option<u64>, capture_time_us: i64, outcome: StepOutcome) {
        // Fails only once the thread is gone, with nobody left to tell.
        let _ = self.sender.unbounded_send(StepArrival {
            ordinal,
            capture_time_us,
            outcome,
        });
    }
}

/// What an ordered subscription's tap notes for the actions thread, on the
/// thread that dispatches each event.
#[derive(Default)]
struct Marks {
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

impl Marks {
    /// Notes `event`, dispatched once the core had received `received` step
    /// results. An event that leaves the session not ready stops `stop`
    /// here and now, without waiting for the actions thread to read it, and
    /// counts a loss: nothing from before it plays after it.
    fn note(&self, event: &ReactorEvent, received: u64, stop: &Mutex<Option<StopCallback>>) {
        if matches!(event, ReactorEvent::StatusChanged(status) if *status != ReactorStatus::Ready) {
            self.losses.fetch_add(1, Ordering::SeqCst);
            let stop = stop.lock().unwrap().clone();
            if let Some(stop) = stop {
                let call = std::panic::AssertUnwindSafe(|| stop());
                if std::panic::catch_unwind(call).is_err() {
                    log::error!("stopping the player panicked as the session was lost");
                }
            }
        }
        let losses = self.losses.load(Ordering::SeqCst);
        self.queue
            .lock()
            .unwrap()
            .push_back(Mark { received, losses });
    }
}

impl ActionsDelivery {
    /// Starts the thread on `events`, a subscription to the core client,
    /// telling `holds` of each chunk and each reason to hold while it lives.
    ///
    /// # Panics
    ///
    /// When the operating system cannot start a thread, as
    /// [`std::thread::spawn`] does.
    pub fn start(
        events: UnboundedReceiver<ReactorEvent>,
        holds: Weak<HoldMonitor>,
    ) -> ActionsDelivery {
        Self::start_with(events, None, Arc::default(), holds)
    }

    /// Starts the thread on a subscription to `reactor` that reads its step
    /// results and its events in the order the data channel delivered them.
    ///
    /// A step's result reaches this thread through the step's own future,
    /// after its events may have: the subscription's tap notes, for each
    /// event, how many step results the core had received, and the thread
    /// hands those on before the event, and holds back one it reads before
    /// an event it came after. A result is waited for at most
    /// [`STEP_RESULT_WAIT`], and dropped if it comes later; a newer one
    /// arriving first ends the wait. An event that leaves the session not
    /// ready waits for none, and stops the player from the tap, as it is
    /// dispatched: nothing from before it plays after it.
    pub fn start_ordered(reactor: &Arc<Reactor>, holds: Weak<HoldMonitor>) -> ActionsDelivery {
        let marks = Arc::new(Marks::default());
        let stop_player: Arc<Mutex<Option<StopCallback>>> = Arc::default();
        let (noted, stop) = (Arc::clone(&marks), Arc::clone(&stop_player));
        let core = Arc::downgrade(reactor);
        let events = reactor.subscribe_tapped(Box::new(move |event| {
            let received = core.upgrade().map_or(0, |r| r.step_results_received());
            noted.note(event, received, &stop);
        }));
        let through = reactor.step_results_received();
        Self::start_with(events, Some((marks, through)), stop_player, holds)
    }

    fn start_with(
        events: UnboundedReceiver<ReactorEvent>,
        marks: Option<(Arc<Marks>, u64)>,
        stop_player: Arc<Mutex<Option<StopCallback>>>,
        holds: Weak<HoldMonitor>,
    ) -> ActionsDelivery {
        let callback = Arc::new(Mutex::new(None));
        let player = Arc::new(Mutex::new(Player::default()));
        let newest_step = Arc::new(Mutex::new(None));
        let episodes = Arc::new(EpisodeTracker::default());
        let pending = Arc::new(PendingCaptures::default());
        let slots = Slots {
            callback: Arc::clone(&callback),
            player: Arc::clone(&player),
            stop_player: Arc::clone(&stop_player),
            newest_step: Arc::clone(&newest_step),
            holds,
        };
        let tracker = Arc::clone(&episodes);
        let captures = Arc::clone(&pending);
        let (sender, steps) = mpsc::unbounded();
        thread::Builder::new()
            .name("reactor-robot-actions".into())
            .spawn(move || {
                let (marks, through) = match marks {
                    Some((marks, through)) => (Some(marks), through),
                    None => (None, 0),
                };
                let mut order = StepOrder {
                    marks,
                    through,
                    held: VecDeque::new(),
                    losses: 0,
                    ready: false,
                };
                deliver(events, steps, &mut order, &slots, &tracker, &captures)
            })
            .expect("failed to start the robot's actions thread");
        ActionsDelivery {
            callback,
            player,
            stop_player,
            newest_step,
            episodes,
            pending,
            steps: StepActions { sender },
        }
    }

    /// What hands the results of a stepped robot's steps to this thread.
    pub fn step_actions(&self) -> StepActions {
        self.steps.clone()
    }

    /// The captures waiting for their actions, for the robot to note each one
    /// it sends.
    pub(crate) fn pending(&self) -> &Arc<PendingCaptures> {
        &self.pending
    }

    /// The episodes as this thread follows them, for the robot to tell of a
    /// boundary it learned first and to read which episode runs.
    pub fn episodes(&self) -> &Arc<EpisodeTracker> {
        &self.episodes
    }

    /// Sets the callback, replacing the one set before. Actions that arrive
    /// while none is set are dropped.
    pub fn set(&self, callback: ActionsCallback) {
        *self.callback.lock().unwrap() = Some(callback);
    }

    /// Sets what plays the actions, replacing what was set before: handed
    /// each chunk the callback is, right before it, so a slow callback never
    /// delays the playback ([`execute`](crate::execute)).
    pub fn set_player(&self, player: ActionsCallback) {
        self.player.lock().unwrap().play = Some(player);
    }

    /// Stops handing chunks to the player until the session is ready again,
    /// after it stopped being ready: for a disconnect the robot asked for.
    ///
    /// Once this returns, the player is offered no chunk, not even one this
    /// thread already took for the connection that ends: a chunk being
    /// handed on when it is called has been by then. The player is offered
    /// chunks again after the next status that is not ready is followed by
    /// one that is, so a ready status of the connection that ends, still
    /// queued, does not reopen it.
    pub fn close_player(&self) {
        self.player.lock().unwrap().gate = Gate::Closed;
    }

    /// Sets what drops everything the player queued, called when the
    /// session stops being ready, so nothing plays while disconnected. With
    /// an ordered subscription ([`ActionsDelivery::start_ordered`]) it is
    /// called by the tap, on the thread that dispatches the event, as soon as
    /// it is, and nothing from before it is handed on after; otherwise on
    /// this thread, after every chunk that came before it was handed on.
    pub fn set_stop_player(&self, stop: StopCallback) {
        *self.stop_player.lock().unwrap() = Some(stop);
    }

    /// The step of the newest chunk handed on since [`ActionsDelivery::forget_steps`],
    /// if any.
    pub fn newest_step(&self) -> Option<u64> {
        *self.newest_step.lock().unwrap()
    }

    /// Forgets the steps handed on, for a new session, whose steps count
    /// from 0 again.
    pub fn forget_steps(&self) {
        self.newest_step.lock().unwrap().take();
    }
}

/// What drops everything a player queued.
pub type StopCallback = Arc<dyn Fn() + Send + Sync + 'static>;

/// What the actions thread hands each chunk to.
struct Slots {
    callback: Arc<Mutex<Option<ActionsCallback>>>,
    player: Arc<Mutex<Player>>,
    stop_player: Arc<Mutex<Option<StopCallback>>>,
    /// The step of the newest chunk handed on.
    newest_step: Arc<Mutex<Option<u64>>>,
    /// What follows the robot's holds.
    holds: Weak<HoldMonitor>,
}

impl Slots {
    fn hold(&self, reason: HoldReason, detail: Option<String>) {
        if let Some(holds) = self.holds.upgrade() {
            holds.hold(reason, detail);
        }
    }
}

/// Calls `callback` with `actions`, logging a panic instead of letting it end
/// the actions thread, so a later chunk still reaches the callback set then.
fn call_guarded(callback: &ActionsCallback, actions: Actions) {
    let call = std::panic::AssertUnwindSafe(|| callback(actions));
    if std::panic::catch_unwind(call).is_err() {
        log::error!("the actions callback panicked; delivery goes on with the next chunk");
    }
}

/// What plays the actions, and whether it may be offered a chunk now.
#[derive(Default)]
struct Player {
    play: Option<ActionsCallback>,
    gate: Gate,
}

/// Whether the player may be offered a chunk.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
enum Gate {
    /// Every chunk is offered.
    #[default]
    Open,
    /// [`ActionsDelivery::close_player`] closed it: no chunk is offered.
    Closed,
    /// Still closed, but the session stopped being ready since it was: the
    /// next ready status opens it.
    Rearmed,
}

/// The step results the actions thread handed on, against the marks the
/// tap noted for each event.
struct StepOrder {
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

    /// Whether the session was lost since the newest event handled, as the
    /// tap counted: what came before the loss is not handed on.
    fn lost(&self) -> bool {
        self.marks
            .as_ref()
            .is_some_and(|marks| marks.losses.load(Ordering::SeqCst) != self.losses)
    }
}

/// The actions thread: one event or step result at a time, until the core
/// client is gone, each event after the step results that came before it.
fn deliver(
    mut events: UnboundedReceiver<ReactorEvent>,
    mut steps: UnboundedReceiver<StepArrival>,
    order: &mut StepOrder,
    slots: &Slots,
    episodes: &EpisodeTracker,
    pending: &PendingCaptures,
) {
    let mut steps_open = true;
    loop {
        // Results held back for an event that was handled since.
        while order.held.front().is_some_and(|arrival| order.due(arrival)) {
            let arrival = order.held.pop_front().unwrap();
            take_step(arrival, order, slots, episodes, pending);
        }
        let event = if steps_open {
            match block_on(future::select(events.next(), steps.next())) {
                Either::Left((Some(event), _)) => event,
                Either::Left((None, _)) => break,
                Either::Right((Some(arrival), _)) => {
                    // Tapped events not read yet may have come before it.
                    if order.held.is_empty() && order.due(&arrival) {
                        take_step(arrival, order, slots, episodes, pending);
                    } else {
                        order.held.push_back(arrival);
                    }
                    continue;
                }
                Either::Right((None, _)) => {
                    steps_open = false;
                    continue;
                }
            }
        } else {
            match block_on(events.next()) {
                Some(event) => event,
                None => break,
            }
        };
        let mark = order
            .marks
            .as_ref()
            .and_then(|marks| marks.queue.lock().unwrap().pop_front());
        if let Some(mark) = mark {
            // A lost session stops at once: it waits for no result.
            let lost = matches!(&event, ReactorEvent::StatusChanged(status) if *status != ReactorStatus::Ready);
            let wait = if lost {
                std::time::Duration::ZERO
            } else {
                STEP_RESULT_WAIT
            };
            take_steps_before(
                mark.received,
                wait,
                &mut steps,
                order,
                slots,
                episodes,
                pending,
            );
            order.losses = mark.losses;
        }
        let message = match event {
            ReactorEvent::Message(message) => message,
            ReactorEvent::StatusChanged(ReactorStatus::Ready) => {
                order.ready = true;
                let mut player = slots.player.lock().unwrap();
                if player.gate == Gate::Rearmed {
                    player.gate = Gate::Open;
                }
                continue;
            }
            ReactorEvent::StatusChanged(_) => {
                // Only the loss of a session that was ready ends the captures
                // sent on it and stops the executor: a status of its connect,
                // read late, does neither.
                let lost = std::mem::take(&mut order.ready);
                if lost {
                    pending.disconnect();
                }
                {
                    let mut player = slots.player.lock().unwrap();
                    if player.gate == Gate::Closed {
                        player.gate = Gate::Rearmed;
                    }
                }
                // With a tap, it stopped the player as the event was
                // dispatched, and nothing played since.
                if lost && order.marks.is_none() {
                    let stop = slots.stop_player.lock().unwrap().clone();
                    if let Some(stop) = stop {
                        stop();
                    }
                }
                if lost {
                    slots.hold(HoldReason::Disconnected, None);
                }
                continue;
            }
            _ => continue,
        };
        match EpisodeMessage::parse(&message) {
            Some(Ok(boundary)) => {
                episodes.observe(&boundary);
                // Only the end of the newest episode: one that ended before
                // another started holds nothing up.
                if let EpisodeMessage::Ended(ended) = &boundary {
                    if episodes.state() == EpisodeState::Ended(ended.id) {
                        let detail = format!("episode {} ended as {}", ended.id, ended.outcome);
                        slots.hold(HoldReason::EpisodeEnded, Some(detail));
                    }
                }
            }
            Some(Err(error)) => log::warn!("refused an episode boundary from the policy: {error}"),
            None => {}
        }
        if policy_disabled(&message) {
            slots.hold(HoldReason::PolicyDisabled, None);
        }
        if let Some(policy) = PolicyMessage::parse(&message) {
            if order.lost() {
                log::debug!("dropped a message from the policy read after the session was lost");
            } else {
                hand_on(policy, slots, episodes, pending);
            }
        }
    }
    pending.disconnect();
}

/// How long the actions thread waits, before an event, for a step result
/// the core received before it: one whose step was dropped unread never
/// comes, and the thread goes on without it.
pub const STEP_RESULT_WAIT: std::time::Duration = std::time::Duration::from_millis(500);

/// Hands on the step results the core had received, `received`, before the
/// event about to be handled: those held back first, then those still on
/// their way, waited for at most `wait`. A newer result arriving first ends
/// the wait, as results reach the thread in the order the core received
/// them. Those still missing then are given up, and dropped if they come.
fn take_steps_before(
    received: u64,
    wait: std::time::Duration,
    steps: &mut UnboundedReceiver<StepArrival>,
    order: &mut StepOrder,
    slots: &Slots,
    episodes: &EpisodeTracker,
    pending: &PendingCaptures,
) {
    while order
        .held
        .front()
        .is_some_and(|arrival| arrival.within(received))
    {
        let arrival = order.held.pop_front().unwrap();
        take_step(arrival, order, slots, episodes, pending);
    }
    let deadline = std::time::Instant::now() + wait;
    while order.through < received && order.held.is_empty() {
        match steps.try_recv() {
            Ok(arrival) if arrival.within(received) => {
                take_step(arrival, order, slots, episodes, pending)
            }
            // A newer one: those before it are not coming.
            Ok(arrival) => order.held.push_back(arrival),
            Err(mpsc::TryRecvError::Closed) => break,
            Err(mpsc::TryRecvError::Empty) if std::time::Instant::now() < deadline => {
                // Received by the core, on its way through the step's future.
                thread::sleep(std::time::Duration::from_millis(1));
            }
            Err(mpsc::TryRecvError::Empty) => break,
        }
    }
    if order.through < received {
        log::debug!(
            "gave up on step results {}..={received}: the core received them, the actions thread never did",
            order.through + 1
        );
        order.through = received;
    }
}

/// Hands on how one step ended, unless its result was given up on, or the
/// session was lost since the newest event handled.
fn take_step(
    arrival: StepArrival,
    order: &mut StepOrder,
    slots: &Slots,
    episodes: &EpisodeTracker,
    pending: &PendingCaptures,
) {
    match (&order.marks, arrival.ordinal) {
        (Some(_), Some(ordinal)) => {
            if ordinal <= order.through {
                log::debug!(
                    "dropped step result {ordinal}: the event after it was handled without it"
                );
                return;
            }
            order.through = ordinal;
            if order.lost() {
                log::debug!("dropped step result {ordinal}: the session was lost");
                return;
            }
        }
        // Never counted: a loss since already ended the wait of its capture.
        (Some(_), None) if order.lost() => return,
        (Some(_), None) => {}
        // Without a tap, a completion read after the loss that followed it
        // is dropped, as a lost session never plays a chunk, and the loss
        // already ended the wait of its capture.
        (None, _) if !order.ready => {
            log::debug!("dropped a step's result read while the session was not ready");
            return;
        }
        (None, _) => {}
    }
    complete_step(arrival, slots, episodes, pending);
}

/// Hands on how a stepped step ended: what its result said, as a message
/// would, or, when it gave no actions, why, to the capture it was requested
/// with.
fn complete_step(
    arrival: StepArrival,
    slots: &Slots,
    episodes: &EpisodeTracker,
    pending: &PendingCaptures,
) {
    let capture_time_us = arrival.capture_time_us;
    let error = match arrival.outcome {
        StepOutcome::Policy(Err(error)) => {
            log::warn!("refused the result of the step of capture {capture_time_us} us: {error}");
            PendingError::InvalidResponse {
                capture_time_us,
                error,
            }
        }
        StepOutcome::Policy(policy) => return hand_on(policy, slots, episodes, pending),
        StepOutcome::NoActions => PendingError::NoActions { capture_time_us },
        StepOutcome::RequestFailed(reason) => PendingError::RequestFailed {
            capture_time_us,
            reason,
        },
    };
    pending.end_without_actions(capture_time_us, error);
}

/// Hands on what the policy said of one step, whether it arrived as a
/// message or in a step's result.
fn hand_on(
    policy: PolicyResult,
    slots: &Slots,
    episodes: &EpisodeTracker,
    pending: &PendingCaptures,
) {
    match policy {
        Ok(PolicyMessage::Actions(actions)) if !episodes.admits(actions.episode_id) => {
            pending.drop_other_episode(&actions);
            log::debug!(
                "dropped the actions of step {}: episode {:?} is not the one running ({:?})",
                actions.step,
                actions.episode_id,
                episodes.state()
            );
        }
        Ok(PolicyMessage::Actions(actions)) => {
            pending.answer(&actions);
            // The newest step of the session, as the model only takes a
            // report on its newest: a late or repeated older chunk keeps it.
            let mut newest = slots.newest_step.lock().unwrap();
            *newest = Some(newest.map_or(actions.step, |n| n.max(actions.step)));
            drop(newest);
            if let Some(holds) = slots.holds.upgrade() {
                holds.chunk(&actions);
            }
            // Called under the lock, so once close_player returns no chunk
            // reaches the player until it is opened again.
            let played = {
                let player = slots.player.lock().unwrap();
                match (&player.play, player.gate) {
                    (Some(play), Gate::Open) => {
                        play(actions.clone());
                        true
                    }
                    _ => false,
                }
            };
            // Taken out of the lock, so the callback may set another.
            let current = slots.callback.lock().unwrap().clone();
            let episode_id = actions.episode_id;
            let taken = played || current.is_some();
            if let Some(current) = current {
                call_guarded(&current, actions);
            }
            // Counted once the callback returned, so a robot waiting for
            // an episode's last step finds it played; actions neither the
            // player nor a callback took were not played, and do not count.
            if let (true, Some(id)) = (taken, episode_id) {
                episodes.count_step(id);
            }
        }
        Ok(PolicyMessage::Failed(failed)) => {
            pending.fail(&failed);
            let detail = format!("step {}: {}", failed.step, failed.reason);
            slots.hold(HoldReason::ActionsFailed, Some(detail));
            log::warn!(
                "the policy failed on step {} (capture {} us): {}",
                failed.step,
                failed.capture_time_us,
                failed.reason
            );
        }
        Err(error) => log::warn!("refused a message from the policy: {error}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::actions::tests::{actions, parse_actions, step_output};
    use serde_json::json;

    #[test]
    fn a_callback_that_panics_never_stops_delivery() {
        let (tx, rx) = futures::channel::mpsc::unbounded();
        let delivery = Arc::new(ActionsDelivery::start(rx, Weak::new()));
        let (seen_tx, seen) = std::sync::mpsc::channel();
        let replace = Arc::clone(&delivery);
        delivery.set(Arc::new(move |_| {
            let seen_tx = seen_tx.clone();
            replace.set(Arc::new(move |actions: Actions| {
                seen_tx.send(actions.step).unwrap();
            }));
            panic!("the first callback panics after setting its replacement");
        }));
        tx.unbounded_send(ReactorEvent::Message(actions())).unwrap();
        let mut second = actions();
        second["data"]["step"] = json!(8);
        tx.unbounded_send(ReactorEvent::Message(second)).unwrap();

        let wait = std::time::Duration::from_secs(5);
        assert_eq!(seen.recv_timeout(wait).unwrap(), 8);
    }

    #[test]
    fn the_player_is_stopped_after_the_chunks_before_a_lost_session() {
        let (tx, rx) = futures::channel::mpsc::unbounded();
        let delivery = ActionsDelivery::start(rx, Weak::new());
        let seen = Arc::new(Mutex::new(Vec::new()));
        let played = Arc::clone(&seen);
        delivery.set_player(Arc::new(move |actions: Actions| {
            played
                .lock()
                .unwrap()
                .push(format!("play {}", actions.step));
        }));
        let stopped = Arc::clone(&seen);
        delivery.set_stop_player(Arc::new(move || {
            stopped.lock().unwrap().push("stop".into())
        }));

        tx.unbounded_send(ReactorEvent::StatusChanged(ReactorStatus::Ready))
            .unwrap();
        tx.unbounded_send(ReactorEvent::Message(actions())).unwrap();
        tx.unbounded_send(ReactorEvent::StatusChanged(ReactorStatus::Disconnected))
            .unwrap();

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while seen.lock().unwrap().len() < 2 && std::time::Instant::now() < deadline {
            thread::sleep(std::time::Duration::from_millis(5));
        }
        assert_eq!(*seen.lock().unwrap(), ["play 7", "stop"]);
    }

    #[test]
    fn an_older_chunk_after_a_newer_one_keeps_the_newest_step() {
        let (tx, rx) = futures::channel::mpsc::unbounded();
        let delivery = ActionsDelivery::start(rx, Weak::new());
        for step in [5, 3] {
            let mut message = actions();
            message["data"]["step"] = json!(step);
            tx.unbounded_send(ReactorEvent::Message(message)).unwrap();
        }
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while delivery.newest_step().is_none() && std::time::Instant::now() < deadline {
            thread::sleep(std::time::Duration::from_millis(5));
        }
        thread::sleep(std::time::Duration::from_millis(20));
        assert_eq!(delivery.newest_step(), Some(5));
    }

    /// A thread whose events come with the step results the core had
    /// received before each, as a tapped subscription notes them.
    /// The event sender, the tap's marks, the thread, and what it played.
    type Ordered = (
        UnboundedSender<ReactorEvent>,
        Arc<Marks>,
        ActionsDelivery,
        Arc<Mutex<Vec<String>>>,
    );

    /// An actions thread on a subscription whose tap the test plays, with
    /// what its player plays and stops, in order.
    fn ordered() -> Ordered {
        let (tx, rx) = futures::channel::mpsc::unbounded();
        let marks = Arc::new(Marks::default());
        let stop_player: Arc<Mutex<Option<StopCallback>>> = Arc::default();
        let delivery = ActionsDelivery::start_with(
            rx,
            Some((Arc::clone(&marks), 0)),
            stop_player,
            Weak::new(),
        );
        let seen = Arc::new(Mutex::new(Vec::new()));
        let played = Arc::clone(&seen);
        delivery.set_player(Arc::new(move |actions: Actions| {
            played
                .lock()
                .unwrap()
                .push(format!("play {}", actions.step));
        }));
        let stopped = Arc::clone(&seen);
        delivery.set_stop_player(Arc::new(move || {
            stopped.lock().unwrap().push("stop".into())
        }));
        (tx, marks, delivery, seen)
    }

    /// Dispatches `event` as the core does once it received `results_before`
    /// step results: the tap first, then the queue.
    fn dispatch(
        tx: &UnboundedSender<ReactorEvent>,
        delivery: &ActionsDelivery,
        marks: &Marks,
        event: ReactorEvent,
        results_before: u64,
    ) {
        marks.note(&event, results_before, &delivery.stop_player);
        tx.unbounded_send(event).unwrap();
    }

    /// The `actions` message of step `step`.
    fn actions_of(step: u64) -> ReactorEvent {
        let mut message = actions();
        message["data"]["step"] = json!(step);
        ReactorEvent::Message(message)
    }

    /// The result of step `step`, the `ordinal`-th the core received.
    fn result_of(delivery: &ActionsDelivery, ordinal: u64, step: u64) {
        let mut message = actions();
        message["data"]["step"] = json!(step);
        let stamp = message["data"]["capture_time_us"].as_i64().unwrap();
        delivery
            .step_actions()
            .deliver(ordinal, stamp, &step_output(Some(&message["data"]), None));
    }

    fn wait_until(seen: &Mutex<Vec<String>>, len: usize) {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while seen.lock().unwrap().len() < len && std::time::Instant::now() < deadline {
            thread::sleep(std::time::Duration::from_millis(5));
        }
    }

    #[test]
    fn a_step_result_received_before_an_event_plays_before_it_is_handled() {
        let (tx, marks, delivery, seen) = ordered();
        dispatch(&tx, &delivery, &marks, actions_of(5), 0);
        // The core received a result, then the next message; the result
        // reaches the thread through its step's future only later.
        dispatch(&tx, &delivery, &marks, actions_of(9), 1);
        let late = thread::spawn(move || {
            thread::sleep(std::time::Duration::from_millis(30));
            result_of(&delivery, 1, 7);
            delivery
        });
        wait_until(&seen, 3);
        let _delivery = late.join().unwrap();
        assert_eq!(*seen.lock().unwrap(), ["play 5", "play 7", "play 9"]);
    }

    #[test]
    fn a_step_result_read_before_an_event_it_came_after_waits_for_that_event() {
        let (tx, marks, delivery, seen) = ordered();
        // The tap noted an event with no result before it, and the core's
        // first result came after it; the result is read before the event
        // is queued.
        marks.note(&actions_of(5), 0, &delivery.stop_player);
        result_of(&delivery, 1, 7);
        thread::sleep(std::time::Duration::from_millis(50));
        assert!(seen.lock().unwrap().is_empty(), "{seen:?}");

        tx.unbounded_send(actions_of(5)).unwrap();
        wait_until(&seen, 2);
        assert_eq!(*seen.lock().unwrap(), ["play 5", "play 7"]);
    }

    #[test]
    fn a_result_that_never_comes_holds_the_next_event_only_so_long_and_is_dropped_late() {
        let (tx, marks, delivery, seen) = ordered();
        let started = std::time::Instant::now();
        dispatch(&tx, &delivery, &marks, actions_of(5), 1);
        wait_until(&seen, 1);
        assert_eq!(*seen.lock().unwrap(), ["play 5"]);
        assert!(started.elapsed() >= STEP_RESULT_WAIT);

        // Given up on: it does not play once it comes, after the message it
        // came before. A newer result still does, and the next event waits
        // for nothing.
        result_of(&delivery, 1, 7);
        result_of(&delivery, 2, 8);
        let next = std::time::Instant::now();
        dispatch(&tx, &delivery, &marks, actions_of(9), 2);
        wait_until(&seen, 3);
        thread::sleep(std::time::Duration::from_millis(20));
        assert_eq!(*seen.lock().unwrap(), ["play 5", "play 8", "play 9"]);
        assert!(next.elapsed() < STEP_RESULT_WAIT);
    }

    #[test]
    fn a_newer_result_ends_the_wait_for_an_older_one() {
        let (tx, marks, delivery, seen) = ordered();
        // Result 1 never comes; result 2, after the message, does.
        let started = std::time::Instant::now();
        dispatch(&tx, &delivery, &marks, actions_of(5), 1);
        result_of(&delivery, 2, 8);
        wait_until(&seen, 2);
        assert_eq!(*seen.lock().unwrap(), ["play 5", "play 8"]);
        assert!(started.elapsed() < STEP_RESULT_WAIT);
    }

    #[test]
    fn a_lost_session_stops_the_player_at_once_and_nothing_from_before_it_plays() {
        let (tx, marks, delivery, seen) = ordered();
        dispatch(
            &tx,
            &delivery,
            &marks,
            ReactorEvent::StatusChanged(ReactorStatus::Ready),
            0,
        );
        // The thread waits for a result the core received before this
        // message, and the session is lost meanwhile.
        dispatch(&tx, &delivery, &marks, actions_of(5), 1);
        thread::sleep(std::time::Duration::from_millis(20));
        let lost = std::time::Instant::now();
        dispatch(
            &tx,
            &delivery,
            &marks,
            ReactorEvent::StatusChanged(ReactorStatus::Disconnected),
            1,
        );
        assert_eq!(*seen.lock().unwrap(), ["stop"], "stopped as dispatched");
        assert!(lost.elapsed() < STEP_RESULT_WAIT);

        // The result and the message from before the loss never play.
        result_of(&delivery, 1, 7);
        thread::sleep(STEP_RESULT_WAIT + std::time::Duration::from_millis(100));
        assert_eq!(*seen.lock().unwrap(), ["stop"]);

        // A new session plays again.
        dispatch(
            &tx,
            &delivery,
            &marks,
            ReactorEvent::StatusChanged(ReactorStatus::Ready),
            1,
        );
        dispatch(&tx, &delivery, &marks, actions_of(9), 1);
        wait_until(&seen, 2);
        assert_eq!(*seen.lock().unwrap(), ["stop", "play 9"]);
    }

    #[test]
    fn a_closed_player_is_offered_nothing_until_a_new_connection_is_ready() {
        let (tx, rx) = futures::channel::mpsc::unbounded();
        let delivery = ActionsDelivery::start(rx, Weak::new());
        let offered = Arc::new(Mutex::new(Vec::new()));
        let player = Arc::clone(&offered);
        delivery.set_player(Arc::new(move |actions: Actions| {
            player.lock().unwrap().push(actions.step);
        }));
        // The callback holds the actions thread on step 7, with step 8 queued
        // behind it, while the robot disconnects.
        let (entered_tx, entered) = std::sync::mpsc::channel();
        let (release, released) = std::sync::mpsc::channel::<()>();
        let released = Mutex::new(released);
        let (seen_tx, seen) = std::sync::mpsc::channel();
        delivery.set(Arc::new(move |actions: Actions| {
            if actions.step == 7 {
                entered_tx.send(()).unwrap();
                released.lock().unwrap().recv().unwrap();
            }
            seen_tx.send(actions.step).unwrap();
        }));
        let step = |step: u64| {
            let mut message = actions();
            message["data"]["step"] = json!(step);
            ReactorEvent::Message(message)
        };
        let status = |status| ReactorEvent::StatusChanged(status);
        let wait = std::time::Duration::from_secs(5);

        tx.unbounded_send(step(7)).unwrap();
        tx.unbounded_send(step(8)).unwrap();
        entered.recv_timeout(wait).unwrap();
        delivery.close_player();
        release.send(()).unwrap();
        // A ready status of the connection that ended does not reopen it.
        tx.unbounded_send(status(ReactorStatus::Ready)).unwrap();
        tx.unbounded_send(step(9)).unwrap();
        tx.unbounded_send(status(ReactorStatus::Disconnected))
            .unwrap();
        tx.unbounded_send(status(ReactorStatus::Connecting))
            .unwrap();
        tx.unbounded_send(status(ReactorStatus::Ready)).unwrap();
        tx.unbounded_send(step(10)).unwrap();

        let steps: Vec<u64> = (0..4).map(|_| seen.recv_timeout(wait).unwrap()).collect();
        assert_eq!(steps, [7, 8, 9, 10]);
        assert_eq!(*offered.lock().unwrap(), [7, 10]);
    }

    /// The wait of a capture whose step ended with `end`, told to a ready
    /// actions thread.
    fn step_ends(stamp: i64, end: impl FnOnce(&StepActions)) -> Result<Actions, PendingError> {
        let (tx, rx) = futures::channel::mpsc::unbounded();
        let delivery = ActionsDelivery::start(rx, Weak::new());
        tx.unbounded_send(ReactorEvent::StatusChanged(ReactorStatus::Ready))
            .unwrap();
        // A chunk of an older capture, read once the thread read the session
        // ready: step outcomes come on a stream of their own, and one read
        // before that would be dropped.
        let mut older = actions();
        older["data"]["capture_time_us"] = json!(stamp - 1);
        tx.unbounded_send(ReactorEvent::Message(older)).unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while delivery.newest_step().is_none() && std::time::Instant::now() < deadline {
            thread::sleep(std::time::Duration::from_millis(5));
        }
        let waiting = delivery.pending().register(stamp);
        end(&delivery.step_actions());
        waiting.result(Some(std::time::Duration::from_secs(5)))
    }

    #[test]
    fn a_step_whose_result_holds_no_actions_ends_its_captures_wait() {
        let stamp = 1_712_345_678_901;
        assert_eq!(
            step_ends(stamp, |steps| steps.deliver(
                1,
                stamp,
                &step_output(None, None)
            )),
            Err(PendingError::NoActions {
                capture_time_us: stamp
            })
        );
    }

    #[test]
    fn a_step_whose_actions_are_refused_ends_its_captures_wait() {
        // The result answers another capture than the one it was requested with.
        let message = actions();
        let stamp = message["data"]["capture_time_us"].as_i64().unwrap() + 1;
        let outcome = step_ends(stamp, |steps| {
            steps.deliver(1, stamp, &step_output(Some(&message["data"]), None))
        });
        assert!(
            matches!(
                outcome,
                Err(PendingError::InvalidResponse {
                    capture_time_us,
                    error: ActionsError::Invalid {
                        field: "capture_time_us",
                        ..
                    },
                }) if capture_time_us == stamp
            ),
            "{outcome:?}"
        );
    }

    #[test]
    fn a_step_whose_request_failed_ends_its_captures_wait() {
        let stamp = 1_712_345_678_901;
        let error = CoreError::InvalidState("not connected".into());
        assert_eq!(
            step_ends(stamp, |steps| steps.fail(None, stamp, &error)),
            Err(PendingError::RequestFailed {
                capture_time_us: stamp,
                reason: error.to_string()
            })
        );
    }

    #[test]
    fn a_step_result_read_after_the_session_was_lost_is_not_played() {
        let (tx, rx) = futures::channel::mpsc::unbounded();
        let delivery = ActionsDelivery::start(rx, Weak::new());
        let seen = Arc::new(Mutex::new(Vec::new()));
        let played = Arc::clone(&seen);
        delivery.set_player(Arc::new(move |actions: Actions| {
            played
                .lock()
                .unwrap()
                .push(format!("play {}", actions.step));
        }));
        let stopped = Arc::clone(&seen);
        delivery.set_stop_player(Arc::new(move || {
            stopped.lock().unwrap().push("stop".into())
        }));

        tx.unbounded_send(ReactorEvent::StatusChanged(ReactorStatus::Ready))
            .unwrap();
        tx.unbounded_send(ReactorEvent::StatusChanged(ReactorStatus::Disconnected))
            .unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while seen.lock().unwrap().is_empty() && std::time::Instant::now() < deadline {
            thread::sleep(std::time::Duration::from_millis(5));
        }
        let message = actions();
        let stamp = message["data"]["capture_time_us"].as_i64().unwrap();
        delivery
            .step_actions()
            .deliver(1, stamp, &step_output(Some(&message["data"]), None));
        thread::sleep(std::time::Duration::from_millis(50));

        assert_eq!(*seen.lock().unwrap(), ["stop"]);
    }

    #[test]
    fn the_actions_thread_delivers_a_step_result_as_it_does_an_actions_message() {
        let (events, receiver) = mpsc::unbounded();
        let delivery = ActionsDelivery::start(receiver, Weak::new());
        let (sender, delivered) = std::sync::mpsc::channel();
        delivery.set(Arc::new(move |actions| sender.send(actions).unwrap()));
        let pending = delivery.pending().register(1_712_345_678_901);
        // Step results are read while the session is ready, as they only come then.
        events
            .unbounded_send(ReactorEvent::StatusChanged(ReactorStatus::Ready))
            .unwrap();
        std::thread::sleep(std::time::Duration::from_millis(20));

        let message = actions();
        delivery.step_actions().deliver(
            1,
            1_712_345_678_901,
            &step_output(Some(&message["data"]), None),
        );
        let wait = std::time::Duration::from_secs(5);
        let stepped = delivered.recv_timeout(wait).unwrap();
        assert_eq!(stepped, parse_actions(&message).unwrap());
        assert_eq!(delivery.newest_step(), Some(7));
        assert_eq!(pending.result(Some(wait)), Ok(stepped.clone()));

        // A message on the events arrives at the same callback, the same.
        events
            .unbounded_send(ReactorEvent::Message(message))
            .unwrap();
        assert_eq!(delivered.recv_timeout(wait).unwrap(), stepped);

        // Once the core client is gone, the thread ends and a step's result
        // is no longer handed on.
        drop(events);
        let steps = delivery.step_actions();
        let deadline = std::time::Instant::now() + wait;
        while !steps.sender.is_closed() {
            assert!(
                std::time::Instant::now() < deadline,
                "the thread never ended"
            );
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
    }
}
