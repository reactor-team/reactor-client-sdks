//! Reconnecting: a robot that loses its session's transport gets it back on
//! its own.
//!
//! A connected robot whose session stops being ready, as a network that
//! drops or a runtime that closes the robot's connection, holds with
//! `disconnected` ([`hold`](crate::hold)) and reconnects, waiting longer
//! after each attempt that fails ([`ReconnectConfig`]). Each attempt resumes
//! the same session when the runtime still keeps it, or starts a new one when
//! it does not, then does what a connect does: joins as `robot` again, sends
//! every field set with [`Robot::set`](crate::Robot::set), publishes the
//! cameras and measures the clock offset.
//!
//! What the lost connection still held is dropped as it goes: the frames
//! queued for its encoders, the captures waiting for their actions, and the
//! rows [`Robot::execute`](crate::Robot::execute) had not played yet. The
//! encoders of the new connection start fresh, so the first frame each camera
//! sends on it is a keyframe, of a capture taken after the reconnect, and the
//! model decodes the stream from there. A frame push already handed to the
//! old connection's transport finishes there first: each attempt waits for
//! it to return before the new connection starts, without a bound, as
//! [`Robot::connect`](crate::Robot::connect) says. A run started with
//! [`Robot::start`](crate::Robot::start) goes on throughout: its sends fail,
//! counted, while the robot is away, and reach the model again once it is
//! back.
//!
//! The callback set with [`Robot::on_connection`](crate::Robot::on_connection)
//! hears of each step ([`ConnectionEvent`]): the robot connected, lost its
//! connection, tries again, is back, or gave up. A robot that gave up, after
//! [`ReconnectConfig::max_attempts`] or on a failure retrying would not fix,
//! is disconnected, and may connect anew.
//!
//! Something has to drive the reconnects: [`Robot::keep_connected`](crate::Robot::keep_connected)
//! returns the future that does, for the host to spawn once, next to the one
//! that feeds the robot its transport's events.

use std::fmt;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Sender};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use futures::lock::{Mutex as AsyncMutex, OwnedMutexGuard};

use crate::future::CancelToken;

/// How a robot spaces its reconnect attempts, and how many it makes.
///
/// The wait before attempt `n`, from 1, is [`initial_ms`](Self::initial_ms)
/// doubled `n - 1` times, at most [`max_ms`](Self::max_ms); the server's own
/// wait, when it asks for one, comes first.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReconnectConfig {
    /// The wait before the first attempt, in milliseconds.
    pub initial_ms: u64,
    /// The longest wait between two attempts, in milliseconds.
    pub max_ms: u64,
    /// How many attempts in a row the robot makes before it gives up; `None`
    /// never gives up on a failure of the moment.
    pub max_attempts: Option<u32>,
}

/// How a robot reconnects unless told otherwise: 250 ms before the first
/// attempt, doubling up to 5 s, and never giving up on a failure of the
/// moment.
pub const DEFAULT_RECONNECT: ReconnectConfig = ReconnectConfig {
    initial_ms: 250,
    max_ms: 5_000,
    max_attempts: None,
};

impl Default for ReconnectConfig {
    fn default() -> Self {
        DEFAULT_RECONNECT
    }
}

impl ReconnectConfig {
    /// The wait before attempt `attempt`, counted from 1: attempt 0 is taken
    /// as 1.
    pub fn delay(&self, attempt: u32) -> Duration {
        let doublings = attempt.saturating_sub(1).min(63);
        let ms = self
            .initial_ms
            .saturating_mul(1_u64 << doublings)
            .min(self.max_ms.max(self.initial_ms));
        Duration::from_millis(ms)
    }

    /// Whether attempt `attempt`, counted from 1, may be made.
    pub fn allows(&self, attempt: u32) -> bool {
        self.max_attempts.is_none_or(|max| attempt <= max)
    }
}

/// Where a robot's connection stands, as [`ConnectionEvent`] tells it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ConnectionState {
    /// [`Robot::connect`](crate::Robot::connect) connected the robot.
    Connected,
    /// The session stopped being ready while the robot wanted it: the robot
    /// holds, and reconnects unless reconnecting is off.
    Disconnected,
    /// The robot is about to try again, after the wait the event names.
    Reconnecting,
    /// The robot is back: joined, its fields set and its cameras published.
    Reconnected,
    /// The robot gave up reconnecting, and is disconnected.
    Failed,
}

impl ConnectionState {
    /// The state as it is named: `connected`, `disconnected`,
    /// `reconnecting`, `reconnected` or `failed`.
    pub fn as_str(self) -> &'static str {
        match self {
            ConnectionState::Connected => "connected",
            ConnectionState::Disconnected => "disconnected",
            ConnectionState::Reconnecting => "reconnecting",
            ConnectionState::Reconnected => "reconnected",
            ConnectionState::Failed => "failed",
        }
    }
}

impl fmt::Display for ConnectionState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// A step of a robot's connection.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConnectionEvent {
    /// Where the connection stands.
    pub state: ConnectionState,
    /// The reconnect attempt, counted from 1 since the connection was lost:
    /// the one about to start for [`ConnectionState::Reconnecting`], the one
    /// that succeeded for [`ConnectionState::Reconnected`], the last one made
    /// for [`ConnectionState::Failed`]; 0 otherwise.
    pub attempt: u32,
    /// The session the robot is connected to: the one it connected or
    /// reconnected to, or the one it lost; `None` when it has none.
    pub session_id: Option<String>,
    /// For a person to read: why the connection was lost, how long the robot
    /// waits before the attempt, why the previous attempt failed, or why it
    /// gave up; `None` when there is nothing to say.
    pub detail: Option<String>,
}

impl ConnectionEvent {
    pub(crate) fn new(state: ConnectionState, attempt: u32) -> Self {
        Self {
            state,
            attempt,
            session_id: None,
            detail: None,
        }
    }

    pub(crate) fn session(mut self, session_id: Option<String>) -> Self {
        self.session_id = session_id;
        self
    }

    pub(crate) fn detail(mut self, detail: impl Into<String>) -> Self {
        self.detail = Some(detail.into());
        self
    }
}

/// The callback each [`ConnectionEvent`] is handed to.
pub type ConnectionCallback = Arc<dyn Fn(ConnectionEvent) + Send + Sync + 'static>;

/// Hands each [`ConnectionEvent`] to a callback, on a thread of its own.
///
/// Events are handed on in the order they were told, one call at a time. An
/// event told while no callback is set is not handed on. A callback that
/// panics is logged. The thread ends when the delivery is dropped, once the
/// events told before are through.
pub struct ConnectionDelivery {
    callback: Arc<Mutex<Option<ConnectionCallback>>>,
    events: Mutex<Sender<ConnectionEvent>>,
}

impl ConnectionDelivery {
    /// Starts the thread.
    ///
    /// # Panics
    ///
    /// When the operating system cannot start a thread, as
    /// [`std::thread::spawn`] does.
    pub fn start() -> ConnectionDelivery {
        let callback: Arc<Mutex<Option<ConnectionCallback>>> = Arc::default();
        let (events, receiver) = mpsc::channel::<ConnectionEvent>();
        let current = Arc::clone(&callback);
        thread::Builder::new()
            .name("reactor-robot-connection".into())
            .spawn(move || {
                for event in receiver {
                    log::info!(
                        "the robot's connection: {} (attempt {})",
                        event.state,
                        event.attempt
                    );
                    // Taken out of the lock, so the callback may set another.
                    let callback = current.lock().unwrap().clone();
                    if let Some(callback) = callback {
                        let state = event.state;
                        if catch_unwind(AssertUnwindSafe(|| callback(event))).is_err() {
                            log::warn!("the connection callback panicked on {state}");
                        }
                    }
                }
            })
            .expect("failed to start the robot's connection thread");
        ConnectionDelivery {
            callback,
            events: Mutex::new(events),
        }
    }

    /// Sets the callback, replacing the one set before.
    pub fn set(&self, callback: ConnectionCallback) {
        *self.callback.lock().unwrap() = Some(callback);
    }

    /// Hands `event` on, without waiting for the callback.
    pub fn emit(&self, event: ConnectionEvent) {
        let _ = self.events.lock().unwrap().send(event);
    }
}

/// Whether a robot wants its connection, and the reconnect it runs to get it
/// back.
///
/// The robot wants it from the moment [`Robot::connect`](crate::Robot::connect)
/// succeeds until [`Robot::disconnect`](crate::Robot::disconnect), or until
/// it gives up reconnecting: only a connection it wants is reconnected.
///
/// A reconnect holds the link's turn from [`Link::begin`] until it drops
/// what that returned, so [`Link::release_and_wait`] returns only once the
/// reconnect it stopped has ended, and nothing it started outlives the
/// disconnect. Dropping the link stops the reconnect running, so a robot
/// dropped while it waits to try again ends its reconnect too.
#[derive(Debug, Default)]
pub struct Link {
    wanted: AtomicBool,
    /// Cancels the reconnect running, if one is.
    reconnect: Mutex<Option<CancelToken>>,
    /// Held by the reconnect running, from its start to its end.
    turn: Arc<AsyncMutex<()>>,
}

/// A reconnect [`Link::begin`] started: what cancels it, and the link's turn,
/// held until this is dropped.
#[derive(Debug)]
pub struct Reconnect {
    /// Cancelled by [`Link::release`], or when the link is dropped.
    pub cancel: CancelToken,
    _turn: OwnedMutexGuard<()>,
}

impl Link {
    /// Whether the robot wants its connection.
    pub fn wanted(&self) -> bool {
        self.wanted.load(Ordering::SeqCst)
    }

    /// The robot connected, and wants to stay so.
    pub fn connected(&self) {
        self.wanted.store(true, Ordering::SeqCst);
    }

    /// The robot no longer wants its connection: stops the reconnect
    /// running, if one is, without waiting for it to end.
    pub fn release(&self) {
        self.wanted.store(false, Ordering::SeqCst);
        if let Some(cancel) = self.reconnect.lock().unwrap().take() {
            cancel.cancel();
        }
    }

    /// [`Link::release`], then waits until the reconnect it stopped, if one
    /// ran, has ended: dropped what [`Link::begin`] returned.
    pub async fn release_and_wait(&self) {
        self.release();
        drop(self.turn.lock().await);
    }

    /// Starts a reconnect, once the one before has ended, and returns it;
    /// `None` when the robot does not want its connection, or a reconnect
    /// already runs.
    pub async fn begin(&self) -> Option<Reconnect> {
        let turn = Arc::clone(&self.turn).lock_owned().await;
        let mut running = self.reconnect.lock().unwrap();
        if !self.wanted() || running.is_some() {
            return None;
        }
        let cancel = CancelToken::new();
        *running = Some(cancel.clone());
        // Released in between: the reconnect is cancelled before it starts.
        if !self.wanted() {
            cancel.cancel();
        }
        Some(Reconnect {
            cancel,
            _turn: turn,
        })
    }

    /// The reconnect started with [`Link::begin`] ended.
    pub fn end(&self) {
        self.reconnect.lock().unwrap().take();
    }
}

impl Drop for Link {
    fn drop(&mut self) {
        if let Ok(running) = self.reconnect.get_mut() {
            if let Some(cancel) = running.take() {
                cancel.cancel();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures::executor::block_on;
    use futures::FutureExt;

    #[test]
    fn the_wait_doubles_from_initial_ms_up_to_max_ms() {
        let config = DEFAULT_RECONNECT;
        let waits: Vec<u128> = (1..=7).map(|n| config.delay(n).as_millis()).collect();
        assert_eq!(waits, [250, 500, 1000, 2000, 4000, 5000, 5000]);
        assert_eq!(config.delay(0), config.delay(1));
        assert_eq!(config.delay(u32::MAX).as_millis(), 5000);
        let flat = ReconnectConfig {
            initial_ms: 300,
            max_ms: 100,
            max_attempts: None,
        };
        assert_eq!(flat.delay(5).as_millis(), 300, "never below initial_ms");
    }

    #[test]
    fn max_attempts_bounds_the_attempts() {
        assert!(DEFAULT_RECONNECT.allows(u32::MAX));
        let three = ReconnectConfig {
            max_attempts: Some(3),
            ..DEFAULT_RECONNECT
        };
        assert!(three.allows(3));
        assert!(!three.allows(4));
    }

    #[test]
    fn a_reconnect_runs_only_while_the_connection_is_wanted_and_one_at_a_time() {
        let link = Link::default();
        assert!(
            block_on(link.begin()).is_none(),
            "not wanted before a connect"
        );
        link.connected();
        let reconnect = block_on(link.begin()).unwrap();
        // One at a time: a second begin waits for the first to end.
        assert!(link.begin().now_or_never().is_none());
        link.release();
        assert!(reconnect.cancel.is_cancelled(), "release stops it");
        link.end();
        drop(reconnect);
        assert!(block_on(link.begin()).is_none());
        link.connected();
        let again = block_on(link.begin()).unwrap();
        assert!(!again.cancel.is_cancelled());
    }

    #[test]
    fn release_and_wait_returns_once_the_reconnect_it_stopped_ended() {
        let link = Link::default();
        link.connected();
        let reconnect = block_on(link.begin()).unwrap();
        let mut waiting = Box::pin(link.release_and_wait());
        assert!((&mut waiting).now_or_never().is_none(), "still running");
        assert!(reconnect.cancel.is_cancelled());
        link.end();
        drop(reconnect);
        assert!(waiting.now_or_never().is_some());
        // With no reconnect running, it returns at once.
        assert!(link.release_and_wait().now_or_never().is_some());
    }

    #[test]
    fn dropping_the_link_stops_the_reconnect_running() {
        let link = Link::default();
        link.connected();
        let reconnect = block_on(link.begin()).unwrap();
        let cancel = reconnect.cancel.clone();
        drop(reconnect);
        drop(link);
        assert!(cancel.is_cancelled());
    }

    #[test]
    fn events_reach_the_callback_in_order() {
        let delivery = ConnectionDelivery::start();
        let (tx, rx) = mpsc::channel();
        let tx = Mutex::new(tx);
        delivery.set(Arc::new(move |event: ConnectionEvent| {
            tx.lock().unwrap().send(event.state).unwrap();
        }));
        for state in [
            ConnectionState::Connected,
            ConnectionState::Disconnected,
            ConnectionState::Reconnecting,
            ConnectionState::Reconnected,
        ] {
            delivery.emit(ConnectionEvent::new(state, 1));
        }
        let heard: Vec<_> = (0..4)
            .map(|_| rx.recv_timeout(Duration::from_secs(5)).unwrap())
            .collect();
        assert_eq!(
            heard,
            [
                ConnectionState::Connected,
                ConnectionState::Disconnected,
                ConnectionState::Reconnecting,
                ConnectionState::Reconnected,
            ]
        );
        assert_eq!(ConnectionState::Failed.to_string(), "failed");
    }
}
