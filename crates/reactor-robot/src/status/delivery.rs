//! The one thread that hands a client its `robot_status` messages, parsed, in
//! the order they arrived.

use std::sync::{Arc, Mutex};
use std::thread;

use futures::channel::mpsc::UnboundedReceiver;
use futures::executor::block_on;
use futures::StreamExt;
use reactor_core::events::ReactorEvent;

use super::RobotStatus;

/// The callback statuses are handed to.
pub type StatusCallback = Arc<dyn Fn(RobotStatus) + Send + Sync + 'static>;

/// Hands the `robot_status` messages of a session to a client's callback, on
/// one thread.
///
/// The thread reads the core client's events in order, parses each
/// `robot_status` and calls the callback with it, so calls follow the order
/// the messages arrived and never overlap. The reply to a `get_robot_status`
/// the client sent arrives as one too. A malformed status is logged and not
/// handed on. The thread ends when the core client is dropped.
pub struct StatusDelivery {
    callback: Arc<Mutex<Option<StatusCallback>>>,
}

impl StatusDelivery {
    /// Starts the thread on `events`, a subscription to the core client.
    ///
    /// # Panics
    ///
    /// When the operating system cannot start a thread, as
    /// [`std::thread::spawn`] does.
    pub fn start(events: UnboundedReceiver<ReactorEvent>) -> StatusDelivery {
        let callback = Arc::new(Mutex::new(None));
        let slot = Arc::clone(&callback);
        thread::Builder::new()
            .name("reactor-robot-status".into())
            .spawn(move || deliver(events, &slot))
            .expect("failed to start the robot status thread");
        StatusDelivery { callback }
    }

    /// Sets the callback, replacing the one set before. Statuses that arrive
    /// while none is set are dropped.
    pub fn set(&self, callback: StatusCallback) {
        *self.callback.lock().unwrap() = Some(callback);
    }
}

/// The status thread: one event at a time, until the core client is gone.
fn deliver(mut events: UnboundedReceiver<ReactorEvent>, callback: &Mutex<Option<StatusCallback>>) {
    while let Some(event) = block_on(events.next()) {
        let ReactorEvent::Message(message) = event else {
            continue;
        };
        match RobotStatus::parse_message(&message) {
            None => {}
            Some(Ok(status)) => {
                // Taken out of the lock, so the callback may set another.
                let current = callback.lock().unwrap().clone();
                if let Some(current) = current {
                    current(status);
                }
            }
            Some(Err(error)) => log::warn!("refused a status from the model: {error}"),
        }
    }
}
