//! Event stream from the core to the host / bindings.
//!
//! Multi-subscriber dispatcher: each [`Dispatcher::subscribe`] returns an
//! independent unbounded receiver; dead receivers are pruned on dispatch.

use std::sync::{Arc, Mutex};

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

thread_local! {
    /// For each dispatcher this thread is dispatching on, by address, the
    /// events dispatched from within that dispatch (by a tap), to deliver
    /// once the event in hand reached every subscriber.
    static NESTED: std::cell::RefCell<Vec<(usize, Vec<ReactorEvent>)>> =
        const { std::cell::RefCell::new(Vec::new()) };
}

/// Fan-out dispatcher.
///
/// Every subscriber gets the events in one order, the order of
/// [`Dispatcher::dispatch`] calls; a tapped subscriber's tap sees each event
/// just before it is queued. Taps run with no lock of the subscriber list
/// held, so a tap may subscribe; an event a tap dispatches is delivered
/// once the event in hand reached every subscriber.
#[derive(Default)]
pub struct Dispatcher {
    subscribers: Mutex<Vec<Arc<Subscriber>>>,
    /// Held for each dispatch, so events reach every subscriber in one order.
    dispatching: Mutex<()>,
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
            .push(Arc::new(Subscriber { sender, tap }));
        rx
    }

    /// Deliver `event` to all live subscribers, pruning closed ones.
    pub fn dispatch(&self, event: ReactorEvent) {
        let key = self as *const Self as usize;
        // From within a tap of this dispatcher: after the event in hand.
        let nested = NESTED.with(|nested| {
            let mut nested = nested.borrow_mut();
            match nested.iter_mut().find(|(k, _)| *k == key) {
                Some((_, queued)) => {
                    queued.push(event.clone());
                    true
                }
                None => {
                    nested.push((key, Vec::new()));
                    false
                }
            }
        });
        if nested {
            return;
        }
        // Leaves this dispatch's queue behind however it ends, a tap's panic
        // included, so the thread's next dispatch is not taken for a nested one.
        struct Done(usize);
        impl Drop for Done {
            fn drop(&mut self) {
                NESTED.with(|nested| nested.borrow_mut().retain(|(k, _)| *k != self.0));
            }
        }
        let _done = Done(key);
        let order = self
            .dispatching
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut next = Some(event);
        while let Some(event) = next {
            self.deliver(&event);
            next = NESTED.with(|nested| {
                let mut nested = nested.borrow_mut();
                let queued = &mut nested.iter_mut().find(|(k, _)| *k == key)?.1;
                (!queued.is_empty()).then(|| queued.remove(0))
            });
        }
        drop(order);
    }

    fn deliver(&self, event: &ReactorEvent) {
        let subscribers = self.subscribers.lock().unwrap().clone();
        let mut closed = false;
        for subscriber in &subscribers {
            if subscriber.sender.is_closed() {
                closed = true;
                continue;
            }
            if let Some(tap) = &subscriber.tap {
                tap(event);
            }
            closed |= subscriber.sender.unbounded_send(event.clone()).is_err();
        }
        if closed {
            self.subscribers
                .lock()
                .unwrap()
                .retain(|subscriber| !subscriber.sender.is_closed());
        }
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

    #[test]
    fn a_tap_may_subscribe_and_dispatch_without_deadlocking() {
        use std::sync::{Arc, Mutex as StdMutex};
        let d = Arc::new(Dispatcher::new());
        let inner = Arc::clone(&d);
        let late: Arc<StdMutex<Option<mpsc::UnboundedReceiver<ReactorEvent>>>> = Arc::default();
        let keep = Arc::clone(&late);
        let mut tapped = d.subscribe_tapped(Box::new(move |event| {
            if matches!(
                event,
                ReactorEvent::StatusChanged(ReactorStatus::Connecting)
            ) {
                *keep.lock().unwrap() = Some(inner.subscribe());
                inner.dispatch(ReactorEvent::StatusChanged(ReactorStatus::Ready));
            }
        }));
        let mut plain = d.subscribe();
        d.dispatch(ReactorEvent::StatusChanged(ReactorStatus::Connecting));

        // The nested event reaches every subscriber after the one in hand.
        for rx in [&mut tapped, &mut plain] {
            assert!(matches!(
                rx.try_recv().unwrap(),
                ReactorEvent::StatusChanged(ReactorStatus::Connecting)
            ));
            assert!(matches!(
                rx.try_recv().unwrap(),
                ReactorEvent::StatusChanged(ReactorStatus::Ready)
            ));
        }
        // Subscribed from the tap: the nested event, not the one in hand.
        let mut late = late.lock().unwrap().take().unwrap();
        assert!(matches!(
            late.try_recv().unwrap(),
            ReactorEvent::StatusChanged(ReactorStatus::Ready)
        ));
    }
}
