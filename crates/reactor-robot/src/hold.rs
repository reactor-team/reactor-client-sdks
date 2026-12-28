//! Holding: the times a robot has no fresh actions to play, and why.
//!
//! A robot that runs out of actions holds where it is until the policy
//! sends it more. A hold starts for one of six reasons ([`HoldReason`]):
//!
//! * **`no_actions`**: no chunk arrived in time. Once a chunk arrived, the
//!   robot waits for the next one until `action_timeout_ms` after the later
//!   of the chunk's arrival and the end of its last row, `rows * dt_ms` after
//!   its capture; before the first chunk of a connection, until
//!   `action_timeout_ms` after the first capture sent.
//! * **`actions_failed`**: the policy failed on a step.
//! * **`disconnected`**: the session stopped being ready.
//! * **`episode_ended`**: the episode running ended, so its chunks still on
//!   their way are dropped.
//! * **`policy_disabled`**: an operator turned the policy off, as the
//!   model's `robot_status` tells.
//! * **`halted`**: [`Robot::halt`](crate::Robot::halt) halted playback.
//!
//! The callback set with [`Robot::on_hold`](crate::Robot::on_hold) hears of
//! each hold once, with the reason it started for: whatever else happens
//! while the robot holds starts no other, but a halt, which takes the place
//! of the hold it finds. A hold ends at the next chunk the robot hands on,
//! and the next reason after that starts a new one. While playback is halted
//! no chunk ends it: the first one computed from a capture taken since
//! [`Robot::resume`](crate::Robot::resume) does.
//!
//! [`Holds`] holds these rules and nothing else: it is told the time, and
//! says when a hold starts and ends. [`HoldMonitor`] follows it on the
//! robot's clock, on a thread of its own, and hands each hold to the
//! callback.

use std::collections::VecDeque;
use std::fmt;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle, ThreadId};
use std::time::Duration;

use serde_json::Value;

use crate::actions::Actions;
use crate::clock::Clock;
use crate::execute::due_us;
use crate::halt::Halt;
use crate::status::ROBOT_STATUS;

/// How long a robot waits for its next chunk before it holds with
/// [`HoldReason::NoActions`], unless told otherwise: one second.
pub const DEFAULT_ACTION_TIMEOUT_MS: u64 = 1000;

/// Why a robot holds.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum HoldReason {
    /// No chunk arrived within `action_timeout_ms`.
    NoActions,
    /// The policy failed on a step, with `actions_failed`.
    ActionsFailed,
    /// The session stopped being ready.
    Disconnected,
    /// The episode running ended.
    EpisodeEnded,
    /// An operator turned the policy off.
    PolicyDisabled,
    /// [`Robot::halt`](crate::Robot::halt) halted playback.
    Halted,
}

impl HoldReason {
    /// The reason as it is named: `no_actions`, `actions_failed`,
    /// `disconnected`, `episode_ended`, `policy_disabled` or `halted`.
    pub fn as_str(self) -> &'static str {
        match self {
            HoldReason::NoActions => "no_actions",
            HoldReason::ActionsFailed => "actions_failed",
            HoldReason::Disconnected => "disconnected",
            HoldReason::EpisodeEnded => "episode_ended",
            HoldReason::PolicyDisabled => "policy_disabled",
            HoldReason::Halted => "halted",
        }
    }
}

impl fmt::Display for HoldReason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// A hold, as it started.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Hold {
    /// Why it started.
    pub reason: HoldReason,
    /// When it started, in microseconds on the robot's
    /// [`Clock`](crate::Clock).
    pub since_us: i64,
    /// The step of the newest chunk the robot handed on in this connection
    /// before the hold; `None` when none was.
    pub last_step: Option<u64>,
    /// What the reason came with, for a person to read: the step that failed
    /// and the policy's error for [`HoldReason::ActionsFailed`], the episode
    /// and how it ended for [`HoldReason::EpisodeEnded`], what
    /// [`Robot::halt`](crate::Robot::halt) was given for
    /// [`HoldReason::Halted`]; `None` otherwise.
    pub detail: Option<String>,
}

/// When a robot holds, on a time it is told.
///
/// At most one hold at a time: a reason that comes while the robot holds
/// starts none, but [`Holds::halt`]. The next chunk ends the hold, unless
/// playback is halted.
#[derive(Debug, Clone)]
pub struct Holds {
    timeout_us: Option<i64>,
    held: Option<Hold>,
    /// When the robot holds with [`HoldReason::NoActions`] if no chunk
    /// arrives first; `None` while it holds, and before anything was sent
    /// or received in the connection.
    deadline_us: Option<i64>,
    last_step: Option<u64>,
    halt: Halt,
    started: u64,
}

impl Holds {
    /// Rules that hold with [`HoldReason::NoActions`] after
    /// `action_timeout_ms` without a chunk, or never with `None`.
    pub fn new(action_timeout_ms: Option<u64>) -> Self {
        let timeout_us =
            action_timeout_ms.map(|ms| i64::try_from(ms.saturating_mul(1000)).unwrap_or(i64::MAX));
        Self {
            timeout_us,
            held: None,
            deadline_us: None,
            last_step: None,
            halt: Halt::default(),
            started: 0,
        }
    }

    /// The hold the robot is in, if any.
    pub fn held(&self) -> Option<&Hold> {
        self.held.as_ref()
    }

    /// How many holds started so far.
    pub fn started(&self) -> u64 {
        self.started
    }

    /// When the robot holds with [`HoldReason::NoActions`] unless a chunk
    /// arrives first, if it will.
    pub fn deadline_us(&self) -> Option<i64> {
        self.deadline_us
    }

    /// A capture was sent at `now_us`: the first since the newest chunk, with
    /// none of this connection yet, starts the wait for one.
    pub fn sent(&mut self, now_us: i64) {
        if self.held.is_none() && self.deadline_us.is_none() {
            self.deadline_us = self.timeout_us.map(|t| now_us.saturating_add(t));
        }
    }

    /// `actions` were handed on at `now_us`: ends the hold the robot was in,
    /// and returns it; the wait for the next chunk starts over from the
    /// later of now and the end of the chunk's last row.
    ///
    /// A chunk whose step is not after the newest one of the connection
    /// brings no fresh rows to play: it changes nothing, so the hold and the
    /// wait go on as they were, and returns `None`. Neither does one that
    /// comes while playback is halted, or that answers a capture taken before
    /// [`Holds::resume`]: it does not play.
    pub fn chunk(&mut self, actions: &Actions, now_us: i64) -> Option<Hold> {
        if matches!(self.last_step, Some(newest) if actions.step <= newest) {
            return None;
        }
        self.last_step = Some(actions.step);
        if !self.halt.admits(actions) {
            return None;
        }
        let end_us = due_us(actions, actions.chunk.rows()).max(now_us);
        self.deadline_us = self.timeout_us.map(|t| end_us.saturating_add(t));
        self.held.take()
    }

    /// Starts a hold for `reason` at `now_us`, and returns it; returns `None`
    /// while the robot already holds, which goes on as it started.
    pub fn hold(
        &mut self,
        reason: HoldReason,
        detail: Option<String>,
        now_us: i64,
    ) -> Option<Hold> {
        if self.held.is_some() {
            return None;
        }
        Some(self.start(reason, detail, now_us))
    }

    /// Playback was halted at `now_us`: starts a hold with
    /// [`HoldReason::Halted`], in place of the current one if any, and returns
    /// it, or `None` when playback was halted already.
    pub fn halt(&mut self, detail: Option<String>, now_us: i64) -> Option<Hold> {
        if self.halt.is_halted() {
            return None;
        }
        self.halt.halt();
        Some(self.start(HoldReason::Halted, detail, now_us))
    }

    /// The halt ended at `now_us`: the next chunk whose capture was taken at
    /// `now_us` or later ends the hold.
    pub fn resume(&mut self, now_us: i64) {
        self.halt.resume(now_us);
    }

    /// Whether playback is halted.
    pub fn is_halted(&self) -> bool {
        self.halt.is_halted()
    }

    fn start(&mut self, reason: HoldReason, detail: Option<String>, now_us: i64) -> Hold {
        self.deadline_us = None;
        self.started += 1;
        let hold = Hold {
            reason,
            since_us: now_us,
            last_step: self.last_step,
            detail,
        };
        self.held = Some(hold.clone());
        hold
    }

    /// Starts a hold with [`HoldReason::NoActions`] when its time came by
    /// `now_us`, and returns it.
    pub fn poll(&mut self, now_us: i64) -> Option<Hold> {
        match self.deadline_us {
            Some(deadline_us) if deadline_us <= now_us => {
                self.hold(HoldReason::NoActions, None, now_us)
            }
            _ => None,
        }
    }

    /// A new connection starts: its steps count from 0 again, and nothing
    /// was sent in it yet. A hold the robot is in goes on until a chunk, and
    /// a halt until [`Holds::resume`].
    pub fn connected(&mut self) {
        self.deadline_us = None;
        self.last_step = None;
    }
}

/// Whether `message` is a `robot_status` that says the policy is off.
pub(crate) fn policy_disabled(message: &Value) -> bool {
    message.get("type").and_then(Value::as_str) == Some(ROBOT_STATUS)
        && message
            .get("data")
            .and_then(|data| data.get("policy_enabled"))
            .and_then(Value::as_bool)
            == Some(false)
}

/// The callback each hold is handed to.
pub type HoldCallback = Arc<dyn Fn(Hold) + Send + Sync + 'static>;

/// Follows [`Holds`] on the robot's clock, and hands each hold to a callback
/// on a thread of its own.
///
/// The thread starts a hold with [`HoldReason::NoActions`] when its time
/// comes, and hands every hold, whatever its reason, to the callback set
/// with [`HoldMonitor::set`], once, in the order they started; one call ends
/// before the next begins. A hold that starts while no callback is set is
/// never handed on, not even to a callback set before it ends, and still
/// lasts until the next chunk. A callback that panics is logged.
///
/// The thread stops when the monitor is dropped, within the call in flight.
pub struct HoldMonitor {
    shared: Arc<Shared>,
    clock: Clock,
    thread: Option<JoinHandle<()>>,
    thread_id: ThreadId,
}

struct Shared {
    state: Mutex<State>,
    wake: Condvar,
}

struct State {
    holds: Holds,
    callback: Option<HoldCallback>,
    /// Holds started while a callback was set, and not handed on yet.
    announce: VecDeque<Hold>,
    stopped: bool,
}

impl State {
    /// `hold` started: logged, and queued for the callback only when one is
    /// set now, so a callback set later never hears of it.
    fn started(&mut self, hold: Hold) {
        log::info!("the robot holds: {}", hold.reason);
        if self.callback.is_some() {
            self.announce.push_back(hold);
        }
    }
}

impl HoldMonitor {
    /// Starts the thread, on `clock`, holding with [`HoldReason::NoActions`]
    /// after `action_timeout_ms` without a chunk, or never with `None`.
    ///
    /// # Panics
    ///
    /// When the operating system cannot start a thread, as
    /// [`std::thread::spawn`] does.
    pub fn start(clock: Clock, action_timeout_ms: Option<u64>) -> HoldMonitor {
        let shared = Arc::new(Shared {
            state: Mutex::new(State {
                holds: Holds::new(action_timeout_ms),
                callback: None,
                announce: VecDeque::new(),
                stopped: false,
            }),
            wake: Condvar::new(),
        });
        let watching = Arc::clone(&shared);
        let thread = thread::Builder::new()
            .name("reactor-robot-hold".into())
            .spawn(move || watch(&watching, clock))
            .expect("failed to start the robot's hold thread");
        let thread_id = thread.thread().id();
        HoldMonitor {
            shared,
            clock,
            thread: Some(thread),
            thread_id,
        }
    }

    /// Sets the callback holds are handed to, replacing the one set before.
    pub fn set(&self, callback: HoldCallback) {
        self.shared.state.lock().unwrap().callback = Some(callback);
    }

    /// The hold the robot is in, if any.
    pub fn held(&self) -> Option<Hold> {
        self.shared.state.lock().unwrap().holds.held().cloned()
    }

    /// A capture was sent, as [`Holds::sent`].
    pub fn sent(&self) {
        let now_us = self.clock.now_us();
        self.update(|holds| {
            holds.sent(now_us);
            None
        });
    }

    /// A chunk was handed on, as [`Holds::chunk`].
    pub fn chunk(&self, actions: &Actions) {
        let now_us = self.clock.now_us();
        self.update(|holds| {
            if let Some(hold) = holds.chunk(actions, now_us) {
                log::debug!(
                    "the robot holds no more ({} since {} us): step {}",
                    hold.reason,
                    hold.since_us,
                    actions.step
                );
            }
            None
        });
    }

    /// Starts a hold for `reason`, as [`Holds::hold`].
    pub fn hold(&self, reason: HoldReason, detail: Option<String>) {
        let now_us = self.clock.now_us();
        self.update(|holds| holds.hold(reason, detail, now_us));
    }

    /// Playback was halted, as [`Holds::halt`].
    pub fn halt(&self, detail: Option<String>) {
        let now_us = self.clock.now_us();
        self.update(|holds| holds.halt(detail, now_us));
    }

    /// The halt ended at `now_us` on the robot's clock, as
    /// [`Holds::resume`].
    pub fn resume(&self, now_us: i64) {
        self.update(|holds| {
            holds.resume(now_us);
            None
        });
    }

    /// Whether playback is halted.
    pub fn is_halted(&self) -> bool {
        self.shared.state.lock().unwrap().holds.is_halted()
    }

    /// A new connection starts, as [`Holds::connected`].
    pub fn connected(&self) {
        self.update(|holds| {
            holds.connected();
            None
        });
    }

    /// Applies `change` and wakes the thread, with the hold it started to
    /// hand on.
    fn update(&self, change: impl FnOnce(&mut Holds) -> Option<Hold>) {
        let mut state = self.shared.state.lock().unwrap();
        if let Some(hold) = change(&mut state.holds) {
            state.started(hold);
        }
        drop(state);
        self.shared.wake.notify_all();
    }
}

impl Drop for HoldMonitor {
    fn drop(&mut self) {
        self.shared.state.lock().unwrap().stopped = true;
        self.shared.wake.notify_all();
        // Dropped from its own callback, the thread ends once that returns.
        if thread::current().id() != self.thread_id {
            if let Some(thread) = self.thread.take() {
                let _ = thread.join();
            }
        }
    }
}

/// The hold thread: hands on each hold started, and starts one when no
/// chunk came in time.
fn watch(shared: &Shared, clock: Clock) {
    let mut state = shared.state.lock().unwrap();
    loop {
        if state.stopped {
            return;
        }
        if let Some(hold) = state.announce.pop_front() {
            let callback = state.callback.clone();
            drop(state);
            if let Some(callback) = callback {
                let reason = hold.reason;
                if catch_unwind(AssertUnwindSafe(|| callback(hold))).is_err() {
                    log::warn!("the hold callback panicked on a hold for {reason}");
                }
            }
            state = shared.state.lock().unwrap();
            continue;
        }
        let now_us = clock.now_us();
        if let Some(hold) = state.holds.poll(now_us) {
            state.started(hold);
            continue;
        }
        state = match state.holds.deadline_us() {
            Some(deadline_us) => {
                let wait = Duration::from_micros(deadline_us.saturating_sub(now_us).max(0) as u64);
                shared.wake.wait_timeout(state, wait).unwrap().0
            }
            None => shared.wake.wait(state).unwrap(),
        };
    }
}
