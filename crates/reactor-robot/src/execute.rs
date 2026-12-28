//! Playing each chunk on the robot's clock: the playback contract.
//!
//! A chunk answers one capture, and its rows are meant to play one after
//! another from that capture on, `dt_ms` apart. They play on the robot's
//! [`Clock`], the one its captures are stamped from, so a row plays when
//! the robot's world is where the policy expected it to be:
//!
//! * **Row `i` is due at `capture_time_us + i * dt_ms`.** It owns the time
//!   from its own due time until the next row's; the last row owns `dt_ms`.
//! * **Late rows are skipped and counted.** A row the player reaches only
//!   once its time has passed is not played, and counts in
//!   [`PlaybackStats::late`]: the first rows of a chunk usually fell due
//!   while the policy computed it. The player goes on with the row whose time
//!   it is, so a robot never plays an action meant for an earlier moment.
//! * **A newer chunk replaces the queue.** A chunk of a later step drops
//!   the rows of the one playing that were not reached yet, counted in
//!   [`PlaybackStats::replaced`], and plays from its own row that is due.
//! * **An older step is ignored.** A chunk whose step is not after the
//!   newest one offered is dropped whole, counted in
//!   [`PlaybackStats::stale`].
//!
//! Steps are counted in the session, and every chunk the robot hands on is
//! of the episode running: one of another episode is dropped before it gets
//! here ([`episode`](crate::episode)). A chunk that plays as its episode ends
//! plays on; the start of another drops the rows of it not reached yet,
//! counted in [`PlaybackStats::cleared`], whether or not a chunk of the new
//! episode came ([`Executor::set_overtaken`]).
//!
//! Once every row of a chunk was reached, played or late, the chunk is
//! done, and what the robot played of it is an [`ExecutedReport`]: its step
//! and the rows played, not those received. A chunk replaced or cleared
//! before its end makes no report.
//!
//! [`Playback`] holds these rules and nothing else: it is told the time,
//! and says which row to play or until when to wait. [`Executor`] plays it
//! on the robot's clock, on a thread of its own, hands each row to a
//! callback and each chunk done to another; [`Robot::execute`](crate::Robot::execute)
//! feeds it the robot's actions, and reports each chunk done to the model
//! ([`executed`](crate::executed)).

use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle, ThreadId};
use std::time::Duration;

use crate::actions::Actions;
use crate::clock::Clock;
use crate::executed::ExecutedReport;

/// When row `row` of `actions` is due, in microseconds on the robot's clock:
/// `capture_time_us + row * dt_ms`, rounded to the microsecond.
///
/// Saturates at `i64::MAX`; a row past the last one has a due time too, the
/// end of the last row's time.
pub fn due_us(actions: &Actions, row: usize) -> i64 {
    let offset_us = (row as f64 * actions.dt_ms * 1000.0).round();
    // A float beyond the range of i64 converts to its bound.
    actions.capture_time_us.saturating_add(offset_us as i64)
}

/// One row of a chunk, handed on when it is due.
#[derive(Debug, Clone, PartialEq)]
pub struct ActionRow {
    /// The chunk the row is part of, with its step, stamp, episode and the
    /// names of its columns.
    pub actions: Arc<Actions>,
    /// The row's index in the chunk, from 0.
    pub index: usize,
    /// When the row was due, in microseconds on the robot's clock.
    pub due_us: i64,
}

impl ActionRow {
    /// The row's values, one per column of the chunk.
    pub fn values(&self) -> &[f64] {
        // `Playback` only makes rows within the chunk.
        self.actions.chunk.row(self.index).unwrap_or_default()
    }

    /// The step that computed the row's chunk.
    pub fn step(&self) -> u64 {
        self.actions.step
    }
}

/// What became of a chunk offered to a [`Playback`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Offer {
    /// The chunk plays from now on. `replaced` rows of the chunk before it
    /// were dropped unplayed.
    Queued {
        /// Rows of the previous chunk that will not play.
        replaced: usize,
    },
    /// The chunk is not after the newest one offered, and was dropped.
    Stale {
        /// The newest step offered.
        newest_step: u64,
    },
}

/// What a [`Playback`] says to do at a given time.
#[derive(Debug, Clone, PartialEq)]
pub enum Next {
    /// Play this row now.
    Play(ActionRow),
    /// Nothing to play before this time, in microseconds on the robot's
    /// clock, unless another chunk is offered first.
    Wait(i64),
    /// Nothing queued.
    Idle,
}

/// What a [`Playback`] did with the chunks offered to it, since it was made.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PlaybackStats {
    /// Chunks queued.
    pub chunks: u64,
    /// Rows played: handed on when due, less those that failed.
    pub played: u64,
    /// Rows handed on whose callback returned [`RowOutcome::Failed`] or
    /// panicked, so they did not play.
    pub failed: u64,
    /// Rows skipped because their time passed before the player reached
    /// them.
    pub late: u64,
    /// Rows dropped unplayed because a newer chunk replaced theirs.
    pub replaced: u64,
    /// Chunks dropped whole because their step was not after the newest.
    pub stale: u64,
    /// Rows dropped unplayed by [`Playback::clear`].
    pub cleared: u64,
}

/// The playback contract, on a time it is told: which row of the newest
/// chunk to play, and when.
///
/// Holds one chunk at a time, the newest offered, and the index of the next
/// row of it to reach. Never reads a clock: every call that depends on the
/// time takes it, in microseconds on the robot's clock.
#[derive(Debug, Default)]
pub struct Playback {
    current: Option<Arc<Actions>>,
    cursor: usize,
    /// Rows of the chunk playing that played so far.
    played_rows: usize,
    /// The report of the newest chunk done, until it is taken.
    done: Option<ExecutedReport>,
    newest_step: Option<u64>,
    stats: PlaybackStats,
}

impl Playback {
    /// Nothing queued, and no step seen yet.
    pub fn new() -> Self {
        Self::default()
    }

    /// Offers a chunk: queued in place of the one playing when its step is
    /// after every step offered before, dropped otherwise.
    pub fn offer(&mut self, actions: impl Into<Arc<Actions>>) -> Offer {
        let actions = actions.into();
        if let Some(newest_step) = self.newest_step.filter(|&newest| actions.step <= newest) {
            self.stats.stale += 1;
            return Offer::Stale { newest_step };
        }
        let replaced = self.queued();
        self.stats.replaced += replaced as u64;
        self.stats.chunks += 1;
        self.newest_step = Some(actions.step);
        self.current = Some(actions);
        self.cursor = 0;
        self.played_rows = 0;
        Offer::Queued { replaced }
    }

    /// What to do at `now_us`: play the row whose time it is, after skipping
    /// every row before it whose time passed; wait for the next row's time;
    /// or nothing, once every row of the chunk was reached.
    ///
    /// Each row is played at most once: a call that returns
    /// [`Next::Play`] moves past that row. The call that finds every row of
    /// the chunk reached returns [`Next::Idle`] and leaves the chunk's
    /// report for [`Playback::take_done`].
    pub fn next(&mut self, now_us: i64) -> Next {
        let Some(actions) = self.current.clone() else {
            return Next::Idle;
        };
        while self.cursor < actions.chunk.rows() {
            let index = self.cursor;
            let due = due_us(&actions, index);
            if now_us < due {
                return Next::Wait(due);
            }
            self.cursor += 1;
            if now_us >= due_us(&actions, index + 1) {
                self.stats.late += 1;
                continue;
            }
            self.stats.played += 1;
            self.played_rows += 1;
            return Next::Play(ActionRow {
                actions,
                index,
                due_us: due,
            });
        }
        self.done = Some(ExecutedReport {
            step: actions.step,
            rows: self.played_rows,
        });
        self.current = None;
        self.played_rows = 0;
        Next::Idle
    }

    /// Takes the report of the newest chunk whose rows were all reached:
    /// its step and the rows of it that played. `None` when no chunk was
    /// done since the last call, or since [`Playback::clear`].
    pub fn take_done(&mut self) -> Option<ExecutedReport> {
        self.done.take()
    }

    /// Tells that `row`, handed on by [`Playback::next`], did not play after
    /// all: counted in [`PlaybackStats::failed`] instead of
    /// [`PlaybackStats::played`], and left out of its chunk's report.
    ///
    /// The stats count it as failed whatever happened since; its chunk's
    /// report leaves it out only while that chunk still plays and no other
    /// row was handed on, as a newer chunk or a later row has its own report.
    pub fn fail(&mut self, row: &ActionRow) {
        if self.stats.played > 0 {
            self.stats.played -= 1;
            self.stats.failed += 1;
        }
        let playing = self
            .current
            .as_ref()
            .is_some_and(|actions| Arc::ptr_eq(actions, &row.actions));
        if playing && self.cursor == row.index + 1 && self.played_rows > 0 {
            self.played_rows -= 1;
        }
    }

    /// Drops the chunk playing, and forgets the steps seen, so the first
    /// chunk offered next is queued whatever its step: for a new session,
    /// whose steps count from 0 again.
    ///
    /// The chunk playing makes no report, and the report of one done but not
    /// taken yet is dropped.
    ///
    /// Returns the rows dropped unplayed, counted in
    /// [`PlaybackStats::cleared`].
    pub fn clear(&mut self) -> usize {
        let cleared = self.queued();
        self.stats.cleared += cleared as u64;
        self.current = None;
        self.cursor = 0;
        self.played_rows = 0;
        self.done = None;
        self.newest_step = None;
        cleared
    }

    /// Drops the chunk playing if `overtaken` says so, without a report.
    /// Returns the rows dropped unplayed, counted in
    /// [`PlaybackStats::cleared`].
    pub fn drop_overtaken(&mut self, overtaken: impl Fn(&Actions) -> bool) -> usize {
        if !self.current.as_deref().is_some_and(overtaken) {
            return 0;
        }
        let dropped = self.queued();
        self.stats.cleared += dropped as u64;
        self.current = None;
        self.cursor = 0;
        self.played_rows = 0;
        dropped
    }

    /// The rows of the chunk playing not reached yet, late or not.
    pub fn queued(&self) -> usize {
        self.current
            .as_ref()
            .map_or(0, |actions| actions.chunk.rows() - self.cursor)
    }

    /// The newest step offered since it was made or cleared.
    pub fn newest_step(&self) -> Option<u64> {
        self.newest_step
    }

    /// What it did so far.
    pub fn stats(&self) -> PlaybackStats {
        self.stats
    }
}

/// What became of a row handed to the execute callback.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum RowOutcome {
    /// The robot played the row.
    #[default]
    Played,
    /// The robot did not play the row: it counts in
    /// [`PlaybackStats::failed`], not as played, and its chunk's
    /// [`ExecutedReport`] leaves it out.
    Failed,
}

/// A callback that returns nothing played every row it was handed.
impl From<()> for RowOutcome {
    fn from((): ()) -> Self {
        RowOutcome::Played
    }
}

/// The callback each row is handed to; it says whether the row played.
pub type RowCallback = Arc<dyn Fn(ActionRow) -> RowOutcome + Send + Sync + 'static>;

/// The callback each chunk's report is handed to, once it is done.
pub type DoneCallback = Arc<dyn Fn(ExecutedReport) + Send + Sync + 'static>;

/// Says whether a chunk may play no more, as one of an episode another took
/// the place of.
pub type OvertakenCheck = Arc<dyn Fn(&Actions) -> bool + Send + Sync + 'static>;

/// Plays a [`Playback`] on the robot's [`Clock`], on a thread of its own.
///
/// The thread hands each row to the callback, the one it started with or the
/// one set last with [`Executor::set`], when it is due, one call at a time,
/// in the order of the rows. It holds that thread while it runs, so a
/// callback that takes longer than `dt_ms` makes the rows after it late, and
/// they are skipped. An executor never runs without a callback, so a chunk
/// offered as soon as it exists has every row that is due handed on. A
/// callback that returns [`RowOutcome::Failed`], or panics, loses that row;
/// the next one plays as usual. It counts as [`PlaybackStats::failed`], not
/// as played, and the chunk's [`ExecutedReport`] leaves it out.
///
/// Once every row of a chunk was reached, the thread hands the chunk's
/// [`ExecutedReport`] to the callback set with [`Executor::on_done`], on the
/// same thread, after the last row's call returned and before any row of
/// the next chunk.
///
/// The thread stops when the executor is dropped, within the call in
/// flight.
pub struct Executor {
    shared: Arc<Shared>,
    thread: Option<JoinHandle<()>>,
    thread_id: ThreadId,
}

struct Shared {
    state: Mutex<State>,
    wake: Condvar,
}

struct State {
    playback: Playback,
    callback: RowCallback,
    on_done: Option<DoneCallback>,
    overtaken: Option<OvertakenCheck>,
    stopped: bool,
}

impl Executor {
    /// Starts the thread, playing on `clock` and handing each row to
    /// `callback`.
    ///
    /// # Panics
    ///
    /// When the operating system cannot start a thread, as
    /// [`std::thread::spawn`] does.
    pub fn start(clock: Clock, callback: RowCallback) -> Executor {
        let shared = Arc::new(Shared {
            state: Mutex::new(State {
                playback: Playback::new(),
                callback,
                on_done: None,
                overtaken: None,
                stopped: false,
            }),
            wake: Condvar::new(),
        });
        let playing = Arc::clone(&shared);
        let thread = thread::Builder::new()
            .name("reactor-robot-execute".into())
            .spawn(move || play(&playing, clock))
            .expect("failed to start the robot's execute thread");
        let thread_id = thread.thread().id();
        Executor {
            shared,
            thread: Some(thread),
            thread_id,
        }
    }

    /// Sets the callback rows are handed to, replacing the one set before.
    pub fn set(&self, callback: RowCallback) {
        self.shared.state.lock().unwrap().callback = callback;
    }

    /// Sets the callback each chunk's report is handed to once its rows were
    /// all reached, replacing the one set before. Reports of chunks done
    /// while none is set are dropped.
    pub fn on_done(&self, callback: DoneCallback) {
        self.shared.state.lock().unwrap().on_done = Some(callback);
    }

    /// Sets what is asked of the chunk playing before each of its rows
    /// ([`Playback::drop_overtaken`]). It runs on the execute thread, and must
    /// not call the executor.
    pub fn set_overtaken(&self, overtaken: OvertakenCheck) {
        self.shared.state.lock().unwrap().overtaken = Some(overtaken);
    }

    /// Offers a chunk to the playback, as [`Playback::offer`].
    pub fn offer(&self, actions: impl Into<Arc<Actions>>) -> Offer {
        let offer = self.shared.state.lock().unwrap().playback.offer(actions);
        if let Offer::Queued { .. } = offer {
            self.shared.wake.notify_all();
        }
        offer
    }

    /// Drops what plays, as [`Playback::clear`].
    pub fn clear(&self) -> usize {
        let cleared = self.shared.state.lock().unwrap().playback.clear();
        self.shared.wake.notify_all();
        cleared
    }

    /// What the playback did so far.
    pub fn stats(&self) -> PlaybackStats {
        self.shared.state.lock().unwrap().playback.stats()
    }
}

impl Drop for Executor {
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

/// The execute thread: waits for each row's time, then hands it on; hands
/// on each chunk's report once it is done.
fn play(shared: &Shared, clock: Clock) {
    let mut state = shared.state.lock().unwrap();
    loop {
        if state.stopped {
            return;
        }
        if let Some(overtaken) = state.overtaken.clone() {
            let dropped = state.playback.drop_overtaken(|actions| overtaken(actions));
            if dropped > 0 {
                log::debug!("dropped {dropped} rows of an episode another took the place of");
            }
        }
        let now_us = clock.now_us();
        match state.playback.next(now_us) {
            Next::Play(row) => {
                let callback = Arc::clone(&state.callback);
                drop(state);
                let (step, index) = (row.step(), row.index);
                let handed = row.clone();
                let played = match catch_unwind(AssertUnwindSafe(|| callback(handed))) {
                    Ok(RowOutcome::Played) => true,
                    // The callback says why, if it wants to: the host's error
                    // is its own to log.
                    Ok(RowOutcome::Failed) => {
                        log::debug!("the execute callback failed row {index} of step {step}");
                        false
                    }
                    Err(_) => {
                        log::warn!("the execute callback panicked on row {index} of step {step}");
                        false
                    }
                };
                state = shared.state.lock().unwrap();
                if !played {
                    state.playback.fail(&row);
                }
            }
            Next::Wait(due_us) => {
                let wait = Duration::from_micros(due_us.saturating_sub(now_us).max(0) as u64);
                state = shared.wake.wait_timeout(state, wait).unwrap().0;
            }
            Next::Idle => match state.playback.take_done() {
                Some(report) => {
                    let on_done = state.on_done.clone();
                    drop(state);
                    if let Some(on_done) = on_done {
                        if catch_unwind(AssertUnwindSafe(|| on_done(report))).is_err() {
                            log::warn!("the execute report panicked on step {}", report.step);
                        }
                    }
                    // Asked again: a chunk offered meanwhile plays at once.
                    state = shared.state.lock().unwrap();
                }
                None => state = shared.wake.wait(state).unwrap(),
            },
        }
    }
}
