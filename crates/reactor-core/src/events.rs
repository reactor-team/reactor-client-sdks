//! Event stream from the core to the host / bindings.
//!
//! Multi-subscriber dispatcher: each [`Dispatcher::subscribe`] returns an
//! independent unbounded receiver; dead receivers are pruned on dispatch.

use std::sync::Mutex;

use futures::channel::mpsc;
use serde_json::Value;

use crate::error::ReactorError;
use crate::protocol::session::Capabilities;
use crate::state::ReactorStatus;

/// Events emitted by [`crate::reactor::Reactor`]. Bindings map these 1:1 to
/// the host SDK's event surface (`on("statusChanged")`, decorators, ...).
#[derive(Debug, Clone)]
pub enum ReactorEvent {
    StatusChanged(ReactorStatus),
    SessionIdChanged(Option<String>),
    /// Application-scoped message from the model.
    Message(Value),
    /// Runtime-scoped (platform) message: capabilities, moderation,
    /// recording lifecycle, ...
    RuntimeMessage(Value),
    /// A remote media track arrived; the actual media object stays in the
    /// host's WebRTC layer, identified by `mid`.
    TrackReceived {
        name: String,
        mid: Option<String>,
    },
    Error(ReactorError),
    CapabilitiesReceived(Capabilities),
}

/// Called with each event as it is dispatched, before it reaches its subscriber.
pub type EventTap = Box<dyn Fn(&ReactorEvent) + Send + Sync>;

/// One subscriber: where its events go, and the tap it sees each one through.
struct Subscriber {
    sender: mpsc::UnboundedSender<ReactorEvent>,
    tap: Option<EventTap>,
}

/// Fan-out dispatcher.
#[derive(Default)]
pub struct Dispatcher {
    subscribers: Mutex<Vec<Subscriber>>,
}

impl Dispatcher {
    pub fn new() -> Self {
        Self::default()
    }

    /// Register a new subscriber. Events dispatched after this call are
    /// delivered to the returned receiver.
    pub fn subscribe(&self) -> mpsc::UnboundedReceiver<ReactorEvent> {
        self.add(None)
    }

    /// Register a subscriber whose `tap` sees each event on the dispatching
    /// thread, before the event is queued for the returned receiver. A
    /// subscriber that reads its events later can note, in the tap, what
    /// stood when each one happened.
    pub fn subscribe_tapped(&self, tap: EventTap) -> mpsc::UnboundedReceiver<ReactorEvent> {
        self.add(Some(tap))
    }

    fn add(&self, tap: Option<EventTap>) -> mpsc::UnboundedReceiver<ReactorEvent> {
        let (sender, rx) = mpsc::unbounded();
        self.subscribers
            .lock()
            .unwrap()
            .push(Subscriber { sender, tap });
        rx
    }

    /// Deliver `event` to all live subscribers, pruning closed ones.
    pub fn dispatch(&self, event: ReactorEvent) {
        let mut subscribers = self.subscribers.lock().unwrap();
        subscribers.retain(|subscriber| {
            if subscriber.sender.is_closed() {
                return false;
            }
            if let Some(tap) = &subscriber.tap {
                tap(&event);
            }
            subscriber.sender.unbounded_send(event.clone()).is_ok()
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fan_out_and_prune() {
        let d = Dispatcher::new();
        let mut a = d.subscribe();
        let b = d.subscribe();
        d.dispatch(ReactorEvent::StatusChanged(ReactorStatus::Connecting));
        assert!(matches!(
            a.try_recv().unwrap(),
            ReactorEvent::StatusChanged(ReactorStatus::Connecting)
        ));
        drop(b);
        d.dispatch(ReactorEvent::StatusChanged(ReactorStatus::Ready));
        assert_eq!(d.subscribers.lock().unwrap().len(), 1);
        assert!(matches!(
            a.try_recv().unwrap(),
            ReactorEvent::StatusChanged(ReactorStatus::Ready)
        ));
    }

    #[test]
    fn a_tap_sees_each_event_before_its_subscriber_can_read_it() {
        use std::sync::{Arc, Mutex};
        let d = Dispatcher::new();
        let seen = Arc::new(Mutex::new(Vec::new()));
        let tap_seen = Arc::clone(&seen);
        let mut rx = d.subscribe_tapped(Box::new(move |event| {
            tap_seen.lock().unwrap().push(format!("{event:?}"));
        }));
        d.dispatch(ReactorEvent::StatusChanged(ReactorStatus::Ready));
        assert_eq!(seen.lock().unwrap().len(), 1);
        assert!(rx.try_recv().is_ok());
        drop(rx);
        d.dispatch(ReactorEvent::StatusChanged(ReactorStatus::Disconnected));
        assert_eq!(
            seen.lock().unwrap().len(),
            1,
            "a closed subscriber's tap is not called"
        );
    }
}
