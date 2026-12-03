//! The managed loop: a tick at a fixed rate, one capture per tick.
//!
//! A robot that runs its own loop calls [`Robot::capture`] and
//! [`Robot::send`] itself. [`Robot::start`] runs that loop for it, at `hz`
//! ticks a second, on a thread of the SDK:
//!
//! * **No drift.** Tick `n` is due at `start + n / hz`, on the monotonic
//!   clock, however long the ticks before it took. A tick that fires late
//!   does not push the ones after it; when the loop falls a whole period or
//!   more behind, the ticks it missed are skipped, counted in
//!   [`RunStats::missed_ticks`], and the next one fires on the grid.
//! * **One stamp per tick.** Each tick reads the robot's [`Clock`] once, as
//!   it fires, and every frame and the state of that tick carry that stamp,
//!   as a [`Capture`] gives them. A frame its reader stamped itself, as one
//!   from a [push source](mod@crate::sources::push) is, keeps its own stamp
//!   ([`CameraFrame::capture_time_us`]).
//! * **Readers in parallel, within half a period.** Each camera and the state
//!   have a reader of their own, which runs on a thread of its own, kept for
//!   the whole run. A tick asks every reader at once and waits for them until
//!   half a period after it fired; what is not back by then is left out of
//!   that tick's capture, counted as [`ReaderStats::late`], and thrown away
//!   when it does come back. A reader still busy when a tick fires is not
//!   asked again: that tick goes without it, counted as
//!   [`ReaderStats::busy`]. So a slow reader costs its own frames, never the
//!   tick, nor another reader's, and never more than one thread.
//!
//! A robot registers its readers with [`Robot::camera`] and [`Robot::state`]
//! ([`registry`](crate::registry)).
//!
//! The run stops with [`RunHandle::stop`] or [`Robot::stop`], within the
//! tick in flight, and with [`Robot::disconnect`]. A host that runs the loop
//! in the foreground maps its interrupt, Ctrl-C, to one of those.
//!
//! [`Robot::capture`]: crate::Robot::capture
//! [`Robot::send`]: crate::Robot::send
//! [`Robot::start`]: crate::Robot::start
//! [`Robot::stop`]: crate::Robot::stop
//! [`Robot::disconnect`]: crate::Robot::disconnect
//! [`Robot::camera`]: crate::Robot::camera
//! [`Robot::state`]: crate::Robot::state

use std::ops::ControlFlow;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender, SyncSender};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use serde_json::Value;

use crate::capture::{Capture, Image, PixelFormat};
use crate::clock::Clock;

/// A camera image a reader returns, owned: the tick copies it into its
/// capture.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CameraFrame {
    /// Width in pixels.
    pub width: u32,
    /// Height in pixels.
    pub height: u32,
    /// Layout of `data`.
    pub format: PixelFormat,
    /// The pixels, `width * height * format.bytes_per_pixel()` bytes.
    pub data: Vec<u8>,
    /// The frame's own stamp, on the robot's [`Clock`], for a frame stamped
    /// when its driver delivered it rather than when the tick fired: the
    /// capture adds it with [`Capture::frame_at`]. `None`, the default, gives
    /// it the tick's stamp.
    pub capture_time_us: Option<i64>,
}

impl CameraFrame {
    /// An RGB8 frame: `data` holds `width * height * 3` bytes. It carries the
    /// tick's stamp.
    pub fn rgb8(width: u32, height: u32, data: Vec<u8>) -> Self {
        Self {
            width,
            height,
            format: PixelFormat::Rgb8,
            data,
            capture_time_us: None,
        }
    }

    /// The same frame with its own stamp, `capture_time_us` on the robot's
    /// [`Clock`], in place of the tick's. A stamp below zero makes the
    /// capture refuse the frame, counted as an empty read.
    pub fn at(mut self, capture_time_us: i64) -> Self {
        self.capture_time_us = Some(capture_time_us);
        self
    }

    fn image(&self) -> Image<'_> {
        Image {
            width: self.width,
            height: self.height,
            format: self.format,
            data: &self.data,
        }
    }
}

/// What one read returned.
enum Reading {
    Frame(CameraFrame),
    State(Value),
}

/// A read: what it read, `None` for nothing this tick, or why it failed.
type ReadFn = Box<dyn FnMut() -> Result<Option<Reading>, String> + Send>;

/// One reader, shared by the runs that use it: a run's thread holds it while
/// it reads.
type SharedReader = Arc<Mutex<ReadFn>>;

/// Which reader a [`ReaderStats`] counts.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum ReaderId {
    /// The reader of this camera.
    Camera(String),
    /// The reader of the robot's state.
    State,
}

/// The readers a run asks at every tick: one per camera, and one for the
/// state.
///
/// A camera reader returns the camera's newest frame, or `None` when it has
/// none this tick; a state reader returns the state as a JSON object, or
/// `None`. Each runs on a thread of its own, never two reads of one reader at
/// once, so it may keep what it needs between reads. A reader that panics,
/// or a fallible one ([`Readers::try_camera`], [`Readers::try_state`]) that
/// fails, loses that read, counted in [`ReaderStats::failed`], and is asked
/// again at the next tick.
#[derive(Default)]
pub struct Readers {
    cameras: Vec<(String, SharedReader)>,
    state: Option<SharedReader>,
}

impl Readers {
    /// No readers.
    pub fn new() -> Self {
        Self::default()
    }

    /// Reads camera `name` with `reader`, replacing the reader it had.
    pub fn camera(
        &mut self,
        name: &str,
        mut reader: impl FnMut() -> Option<CameraFrame> + Send + 'static,
    ) -> &mut Self {
        self.try_camera(name, move || Ok(reader()))
    }

    /// Reads camera `name` with `reader`, which may fail, replacing the reader
    /// it had. A read that fails is logged with its reason and counted in
    /// [`ReaderStats::failed`].
    pub fn try_camera(
        &mut self,
        name: &str,
        mut reader: impl FnMut() -> Result<Option<CameraFrame>, String> + Send + 'static,
    ) -> &mut Self {
        let read: ReadFn = Box::new(move || reader().map(|f| f.map(Reading::Frame)));
        let read = Arc::new(Mutex::new(read));
        match self.cameras.iter_mut().find(|(camera, _)| camera == name) {
            Some((_, slot)) => *slot = read,
            None => self.cameras.push((name.to_owned(), read)),
        }
        self
    }

    /// Reads the robot's state with `reader`, replacing the reader it had.
    pub fn state(
        &mut self,
        mut reader: impl FnMut() -> Option<Value> + Send + 'static,
    ) -> &mut Self {
        self.try_state(move || Ok(reader()))
    }

    /// Reads the robot's state with `reader`, which may fail, replacing the
    /// reader it had. A read that fails is logged with its reason and counted
    /// in [`ReaderStats::failed`].
    pub fn try_state(
        &mut self,
        mut reader: impl FnMut() -> Result<Option<Value>, String> + Send + 'static,
    ) -> &mut Self {
        let read: ReadFn = Box::new(move || reader().map(|s| s.map(Reading::State)));
        self.state = Some(Arc::new(Mutex::new(read)));
        self
    }

    /// Whether the state has a reader.
    pub fn has_state(&self) -> bool {
        self.state.is_some()
    }

    /// The cameras with a reader, in the order they were first given one.
    pub fn cameras(&self) -> Vec<String> {
        self.cameras.iter().map(|(name, _)| name.clone()).collect()
    }

    /// Whether there is no reader at all.
    pub fn is_empty(&self) -> bool {
        self.cameras.is_empty() && self.state.is_none()
    }

    /// Every reader, cameras first, as the run asks them.
    fn all(&self) -> Vec<(ReaderId, SharedReader)> {
        let cameras = self
            .cameras
            .iter()
            .map(|(name, reader)| (ReaderId::Camera(name.clone()), Arc::clone(reader)));
        let state = self
            .state
            .iter()
            .map(|reader| (ReaderId::State, Arc::clone(reader)));
        cameras.chain(state).collect()
    }
}

/// Why a run did not start.
#[derive(Debug, Clone, PartialEq, thiserror::Error)]
pub enum RunError {
    /// `hz` is zero, negative or not a number.
    #[error("a robot runs at a rate above zero, got hz={hz}")]
    InvalidRate {
        /// The rate that was asked for.
        hz: f64,
    },
    /// No `hz` was given, and the model's session does not state its rate.
    #[error("the model does not state its rate; pass hz")]
    NoRate,
    /// There is no reader to ask.
    #[error("the robot has no camera or state reader to run")]
    NoReaders,
    /// The robot is not connected.
    #[error("the robot is not connected")]
    NotConnected,
    /// The robot already runs.
    #[error("the robot already runs")]
    AlreadyRunning,
    /// A camera reader is for a camera the robot did not publish.
    #[error("the robot did not publish camera {camera:?}; its cameras are {published:?}")]
    UnknownCamera {
        /// The camera of the reader.
        camera: String,
        /// The cameras the robot published.
        published: Vec<String>,
    },
}

/// What one reader did during a run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReaderStats {
    /// The reader.
    pub reader: ReaderId,
    /// Reads back in time, with something for the capture.
    pub read: u64,
    /// Reads back in time with nothing: the reader returned `None`, or a
    /// frame its capture refused.
    pub empty: u64,
    /// Reads not back by half a period after their tick: the tick went
    /// without them.
    pub late: u64,
    /// Ticks the reader was not asked at, as it was still reading.
    pub busy: u64,
    /// Reads that panicked or failed.
    pub failed: u64,
}

impl ReaderStats {
    fn new(reader: ReaderId) -> Self {
        Self {
            reader,
            read: 0,
            empty: 0,
            late: 0,
            busy: 0,
            failed: 0,
        }
    }
}

/// What a run did so far.
#[derive(Debug, Clone, PartialEq)]
pub struct RunStats {
    /// The rate the run ticks at.
    pub hz: f64,
    /// Ticks fired.
    pub ticks: u64,
    /// Ticks skipped, as the loop fell a whole period or more behind.
    pub missed_ticks: u64,
    /// Captures sent.
    pub sent: u64,
    /// Captures not sent, as sending them failed.
    pub send_errors: u64,
    /// Ticks with nothing to send: no reader came back in time with
    /// something.
    pub empty_ticks: u64,
    /// Each reader, cameras first, then the state.
    pub readers: Vec<ReaderStats>,
}

/// The stop flag of a run, which wakes it at once.
#[derive(Default)]
struct StopSignal {
    stopped: Mutex<bool>,
    wake: Condvar,
}

impl StopSignal {
    fn stop(&self) {
        *self.stopped.lock().unwrap() = true;
        self.wake.notify_all();
    }

    fn stopped(&self) -> bool {
        *self.stopped.lock().unwrap()
    }

    /// Waits until `instant`, or until stopped; returns whether stopped.
    fn wait_until(&self, instant: Instant) -> bool {
        let mut stopped = self.stopped.lock().unwrap();
        loop {
            if *stopped {
                return true;
            }
            let now = Instant::now();
            if now >= instant {
                return false;
            }
            stopped = self.wake.wait_timeout(stopped, instant - now).unwrap().0;
        }
    }
}

/// A run in progress, or ended: to stop it, wait for it, and read its
/// [`RunStats`]. Cloning it gives another handle on the same run.
#[derive(Clone)]
pub struct RunHandle {
    stop: Arc<StopSignal>,
    /// Set once the loop left its last tick: nothing of the run is sent
    /// after it.
    finished: Arc<AtomicBool>,
    stats: Arc<Mutex<RunStats>>,
    thread: Arc<Mutex<Option<JoinHandle<()>>>>,
}

impl RunHandle {
    /// Stops the run, without waiting: the tick in flight sends what it has
    /// gathered, and no tick fires after it. Stopping a run that already
    /// ended does nothing.
    pub fn stop(&self) {
        self.stop.stop();
    }

    /// Whether the run was asked to stop, or ended on its own. A run asked
    /// to stop may still be finishing its tick in flight: see
    /// [`RunHandle::finished`].
    pub fn stopped(&self) -> bool {
        self.stop.stopped()
    }

    /// Whether the run's loop has left its last tick: it sends nothing more,
    /// and its statistics are final.
    pub fn finished(&self) -> bool {
        self.finished.load(Ordering::Acquire)
    }

    /// Waits until the run ends, and returns what it did.
    ///
    /// Returns once the loop's own thread ends, within a tick of
    /// [`RunHandle::stop`]: never later because of a reader stuck in a read,
    /// whose thread ends once that read returns. Every handle on the run
    /// waits so, however many wait at once, and gets the same final
    /// statistics.
    pub fn wait(&self) -> RunStats {
        // Held across the join, so a second waiter waits behind the first
        // rather than finding the thread taken and returning early.
        let mut thread = self.thread.lock().unwrap();
        if let Some(thread) = thread.take() {
            let _ = thread.join();
        }
        drop(thread);
        self.stats()
    }

    /// What the run did so far.
    pub fn stats(&self) -> RunStats {
        self.stats.lock().unwrap().clone()
    }
}

/// Starts a run of `readers` at `hz` ticks a second, stamped on `clock`,
/// handing each tick's capture to `send`.
///
/// The loop behind [`Robot::start`](crate::Robot::start), which sends to the
/// robot; this one sends wherever `send` does. `send` runs on the loop's
/// thread, once per tick that gathered anything, and returns
/// `ControlFlow::Continue(true)` once it sent the capture,
/// `ControlFlow::Continue(false)` when it could not, counted in
/// [`RunStats::send_errors`], and `ControlFlow::Break(())` to end the run.
/// It holds the tick while it runs, so it hands slow work off.
///
/// The first tick fires at once. See the [module](self) for how the ticks
/// and the readers are timed.
///
/// # Errors
///
/// [`RunError::InvalidRate`] for an `hz` that is not above zero, or whose
/// period is under a microsecond; [`RunError::NoReaders`] when `readers` is
/// empty.
pub fn start(
    readers: &Readers,
    hz: f64,
    clock: Clock,
    send: impl FnMut(Capture) -> ControlFlow<(), bool> + Send + 'static,
) -> Result<RunHandle, RunError> {
    let period = period_of(hz)?;
    if readers.is_empty() {
        return Err(RunError::NoReaders);
    }
    let (results_tx, results) = mpsc::channel();
    let workers: Vec<Worker> = readers
        .all()
        .into_iter()
        .enumerate()
        .map(|(index, (id, reader))| Worker::spawn(index, id, reader, results_tx.clone()))
        .collect();
    let stats = Arc::new(Mutex::new(RunStats {
        hz,
        ticks: 0,
        missed_ticks: 0,
        sent: 0,
        send_errors: 0,
        empty_ticks: 0,
        readers: workers
            .iter()
            .map(|w| ReaderStats::new(w.id.clone()))
            .collect(),
    }));
    let stop = Arc::new(StopSignal::default());
    let finished = Arc::new(AtomicBool::new(false));
    let ticker = Ticker {
        period,
        clock,
        workers,
        results,
        stats: Arc::clone(&stats),
        stop: Arc::clone(&stop),
        finished: Arc::clone(&finished),
    };
    let thread = thread::Builder::new()
        .name("reactor-robot-tick".into())
        .spawn(move || ticker.run(send))
        .expect("spawn the robot's tick thread");
    Ok(RunHandle {
        stop,
        finished,
        stats,
        thread: Arc::new(Mutex::new(Some(thread))),
    })
}

/// The period of `hz` ticks a second.
pub(crate) fn period_of(hz: f64) -> Result<Duration, RunError> {
    if !(hz.is_finite() && hz > 0.0) {
        return Err(RunError::InvalidRate { hz });
    }
    // A rate so low its period overflows a Duration is refused, not a panic.
    let period = Duration::try_from_secs_f64(1.0 / hz).map_err(|_| RunError::InvalidRate { hz })?;
    if period < Duration::from_micros(1) {
        return Err(RunError::InvalidRate { hz });
    }
    Ok(period)
}

/// A reader's thread, kept for the whole run.
struct Worker {
    id: ReaderId,
    /// Set while the reader reads.
    busy: Arc<AtomicBool>,
    /// The tick to read for; closed when the run ends.
    ask: SyncSender<u64>,
}

/// A read that came back: the reader's index, its tick, and what it read.
type Answer = (usize, u64, Result<Option<Reading>, String>);

impl Worker {
    fn spawn(index: usize, id: ReaderId, reader: SharedReader, answers: Sender<Answer>) -> Self {
        // Asked only while idle, so one slot is all it ever holds.
        let (ask, asked) = mpsc::sync_channel::<u64>(1);
        let busy = Arc::new(AtomicBool::new(false));
        let done = Arc::clone(&busy);
        let name = match &id {
            ReaderId::Camera(camera) => format!("reactor-robot-read-{camera}"),
            ReaderId::State => "reactor-robot-read-state".into(),
        };
        thread::Builder::new()
            .name(name)
            .spawn(move || {
                for tick in asked {
                    let reading = {
                        let mut read = lock(&reader);
                        catch_unwind(AssertUnwindSafe(&mut *read))
                            .unwrap_or_else(|_| Err("it panicked".into()))
                    };
                    done.store(false, Ordering::Release);
                    if answers.send((index, tick, reading)).is_err() {
                        return;
                    }
                }
            })
            .expect("spawn a robot reader thread");
        Self { id, busy, ask }
    }
}

/// A reader's lock, which a panic inside a read never poisons as the panic
/// is caught while it is held; taken all the same if one did.
fn lock(reader: &SharedReader) -> MutexGuard<'_, ReadFn> {
    reader
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

struct Ticker {
    period: Duration,
    clock: Clock,
    workers: Vec<Worker>,
    results: Receiver<Answer>,
    stats: Arc<Mutex<RunStats>>,
    stop: Arc<StopSignal>,
    finished: Arc<AtomicBool>,
}

/// Marks a run finished as its loop exits, however it exits.
struct Finished(Arc<AtomicBool>);

impl Drop for Finished {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Release);
    }
}

impl Ticker {
    fn run(self, mut send: impl FnMut(Capture) -> ControlFlow<(), bool>) {
        let _finished = Finished(Arc::clone(&self.finished));
        let start = Instant::now();
        let mut tick: u64 = 0;
        loop {
            if self.stop.wait_until(start + self.period_times(tick)) {
                break;
            }
            match self.tick(tick).map(&mut send) {
                None => self.stats.lock().unwrap().empty_ticks += 1,
                Some(ControlFlow::Break(())) => break,
                Some(ControlFlow::Continue(true)) => self.stats.lock().unwrap().sent += 1,
                Some(ControlFlow::Continue(false)) => self.stats.lock().unwrap().send_errors += 1,
            }
            tick = self.next_tick(start, tick);
        }
        // The workers drop with the ticker, which closes what they are asked
        // on: each thread ends once its read in flight returns.
        self.stop.stop();
    }

    /// The tick after `tick`: the next one on the grid, or, when the loop
    /// fell a whole period or more behind, the newest one already due, which
    /// fires at once; those in between are skipped.
    fn next_tick(&self, start: Instant, tick: u64) -> u64 {
        let elapsed = start.elapsed().as_nanos();
        let due = u64::try_from(elapsed / self.period.as_nanos()).unwrap_or(u64::MAX);
        let next = (tick + 1).max(due);
        if next > tick + 1 {
            self.stats.lock().unwrap().missed_ticks += next - tick - 1;
        }
        next
    }

    fn period_times(&self, tick: u64) -> Duration {
        let nanos = self.period.as_nanos().saturating_mul(u128::from(tick));
        Duration::from_nanos(u64::try_from(nanos).unwrap_or(u64::MAX))
    }

    /// Fires tick `tick`: stamps it, asks every idle reader, and gathers
    /// what comes back within half a period. `None` when nothing did.
    fn tick(&self, tick: u64) -> Option<Capture> {
        let mut capture = Capture::new(&self.clock);
        let deadline = Instant::now() + self.period / 2;
        let mut asked = vec![false; self.workers.len()];
        {
            let mut stats = self.stats.lock().unwrap();
            stats.ticks += 1;
            for (index, worker) in self.workers.iter().enumerate() {
                if worker.busy.swap(true, Ordering::AcqRel) {
                    stats.readers[index].busy += 1;
                    continue;
                }
                asked[index] = worker.ask.try_send(tick).is_ok();
                if !asked[index] {
                    worker.busy.store(false, Ordering::Release);
                }
            }
        }
        let mut waiting = asked.iter().filter(|a| **a).count();
        let mut gathered = false;
        while waiting > 0 {
            let left = deadline.saturating_duration_since(Instant::now());
            let (index, answered, reading) = match self.results.recv_timeout(left) {
                Ok(answer) => answer,
                Err(RecvTimeoutError::Timeout | RecvTimeoutError::Disconnected) => break,
            };
            if answered != tick {
                // A late read of an earlier tick, already counted as late.
                continue;
            }
            asked[index] = false;
            waiting -= 1;
            gathered |= self.add(&mut capture, index, reading);
        }
        let mut stats = self.stats.lock().unwrap();
        for (index, late) in asked.into_iter().enumerate() {
            if late {
                stats.readers[index].late += 1;
            }
        }
        gathered.then_some(capture)
    }

    /// Adds what reader `index` read to `capture`; returns whether it added
    /// anything.
    fn add(
        &self,
        capture: &mut Capture,
        index: usize,
        reading: Result<Option<Reading>, String>,
    ) -> bool {
        let id = &self.workers[index].id;
        let added = match reading {
            Err(why) => {
                log::warn!("robot reader {id:?} failed: {why}; it is asked again at the next tick");
                self.stats.lock().unwrap().readers[index].failed += 1;
                return false;
            }
            Ok(None) => false,
            Ok(Some(Reading::Frame(frame))) => {
                let ReaderId::Camera(camera) = id else {
                    unreachable!("only a camera reader reads frames")
                };
                let added = match frame.capture_time_us {
                    Some(stamp) => capture.frame_at(camera, frame.image(), stamp),
                    None => capture.frame(camera, frame.image()),
                };
                match added {
                    Ok(()) => true,
                    Err(error) => {
                        log::warn!("robot reader {id:?} read a frame the capture refused: {error}");
                        false
                    }
                }
            }
            Ok(Some(Reading::State(state))) => match capture.state(state) {
                Ok(()) => true,
                Err(error) => {
                    log::warn!("robot reader {id:?} read a state the capture refused: {error}");
                    false
                }
            },
        };
        let mut stats = self.stats.lock().unwrap();
        if added {
            stats.readers[index].read += 1;
        } else {
            stats.readers[index].empty += 1;
        }
        added
    }
}

#[cfg(test)]
mod period_tests {
    use super::*;

    #[test]
    fn a_rate_whose_period_overflows_is_refused_not_a_panic() {
        for hz in [1e-300, f64::MIN_POSITIVE] {
            assert!(
                matches!(period_of(hz), Err(RunError::InvalidRate { .. })),
                "{hz}"
            );
        }
        assert_eq!(period_of(50.0).unwrap(), Duration::from_millis(20));
    }
}
