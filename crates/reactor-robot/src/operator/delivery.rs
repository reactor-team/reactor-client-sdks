//! The queue that hands items to one of an operator's callbacks, on a thread
//! of its own, in the order they were pushed: the frames of its watched
//! views, and its joined actions and episode boundaries.

use std::collections::VecDeque;
use std::sync::{Arc, Condvar, Mutex as SyncMutex};
use std::thread;

/// A callback a [`Delivery`] hands its items to.
pub(super) type DeliveryCallback<T> = Arc<dyn Fn(T) + Send + Sync + 'static>;

/// Hands items to one of the operator's callbacks, on a thread of its own,
/// in the order they were pushed.
pub(super) struct Delivery<T> {
    queue: SyncMutex<DeliveryQueue<T>>,
    ready: Condvar,
    /// The most items waiting; one more drops the oldest that `keep` lets go.
    capacity: usize,
    /// The most bytes of items waiting; past it, the oldest that `keep` lets
    /// go is dropped.
    max_bytes: usize,
    /// The bytes of one item, as counted against `max_bytes`.
    bytes_of: fn(&T) -> usize,
    /// Whether an item must never be dropped to make room.
    keep: fn(&T) -> bool,
    callback: SyncMutex<Option<DeliveryCallback<T>>>,
}

struct DeliveryQueue<T> {
    items: VecDeque<T>,
    /// The bytes of the items queued.
    bytes: usize,
    closed: bool,
}

impl<T: Send + 'static> Delivery<T> {
    /// A delivery with no thread, for [`Delivery::start_keeping`] and the
    /// tests.
    pub(super) fn new(
        capacity: usize,
        max_bytes: usize,
        bytes_of: fn(&T) -> usize,
        keep: fn(&T) -> bool,
    ) -> Delivery<T> {
        Delivery {
            queue: SyncMutex::new(DeliveryQueue {
                items: VecDeque::new(),
                bytes: 0,
                closed: false,
            }),
            ready: Condvar::new(),
            capacity,
            max_bytes,
            bytes_of,
            keep,
            callback: SyncMutex::new(None),
        }
    }

    pub(super) fn start(
        name: &str,
        capacity: usize,
        max_bytes: usize,
        bytes_of: fn(&T) -> usize,
    ) -> Arc<Delivery<T>> {
        Self::start_keeping(name, capacity, max_bytes, bytes_of, |_| false)
    }

    /// A delivery that never drops an item `keep` holds to, so that while the
    /// queue is full of those it grows past `capacity`.
    pub(super) fn start_keeping(
        name: &str,
        capacity: usize,
        max_bytes: usize,
        bytes_of: fn(&T) -> usize,
        keep: fn(&T) -> bool,
    ) -> Arc<Delivery<T>> {
        let delivery = Arc::new(Delivery::new(capacity, max_bytes, bytes_of, keep));
        let thread = Arc::clone(&delivery);
        thread::Builder::new()
            .name(name.into())
            .spawn(move || thread.deliver())
            .unwrap_or_else(|e| panic!("failed to start the operator's thread {name}: {e}"));
        delivery
    }

    pub(super) fn set(&self, callback: DeliveryCallback<T>) {
        *self.callback.lock().unwrap() = Some(callback);
    }

    pub(super) fn push(&self, item: T) {
        // Pushed while no callback is set: dropped, not kept for one set later.
        if self.callback.lock().unwrap().is_none() {
            return;
        }
        let mut queue = self.queue.lock().unwrap();
        if queue.closed {
            return;
        }
        queue.bytes += (self.bytes_of)(&item);
        queue.items.push_back(item);
        // The newest is never dropped: only the oldest before it that `keep`
        // lets go.
        while queue.items.len() > self.capacity
            || (queue.bytes > self.max_bytes && queue.items.len() > 1)
        {
            let older = queue.items.len() - 1;
            let Some(oldest) = queue
                .items
                .iter()
                .take(older)
                .position(|item| !(self.keep)(item))
            else {
                break;
            };
            let dropped = queue.items.remove(oldest).expect("an item where found");
            queue.bytes -= (self.bytes_of)(&dropped);
        }
        self.ready.notify_one();
    }

    /// Drops every queued item `keep` refuses.
    pub(super) fn retain(&self, keep: impl Fn(&T) -> bool) {
        let mut queue = self.queue.lock().unwrap();
        queue.items.retain(keep);
        queue.bytes = queue.items.iter().map(self.bytes_of).sum();
    }

    /// The items queued, oldest first, for a test to look at.
    #[cfg(test)]
    pub(super) fn with_queued<R>(&self, look: impl FnOnce(&VecDeque<T>, usize) -> R) -> R {
        let queue = self.queue.lock().unwrap();
        look(&queue.items, queue.bytes)
    }

    pub(super) fn close(&self) {
        let mut queue = self.queue.lock().unwrap();
        queue.closed = true;
        queue.items.clear();
        queue.bytes = 0;
        self.ready.notify_one();
    }

    /// The delivery thread: one item at a time, until the operator is gone.
    fn deliver(&self) {
        loop {
            let item = {
                let mut queue = self.queue.lock().unwrap();
                loop {
                    if queue.closed {
                        return;
                    }
                    if let Some(next) = queue.items.pop_front() {
                        queue.bytes -= (self.bytes_of)(&next);
                        break next;
                    }
                    queue = self.ready.wait(queue).unwrap();
                }
            };
            // Taken out of the lock, so the callback may set another.
            let current = self.callback.lock().unwrap().clone();
            if let Some(current) = current {
                // A panic is logged, and the thread goes on with the next item.
                let call = std::panic::AssertUnwindSafe(|| current(item));
                if std::panic::catch_unwind(call).is_err() {
                    log::error!("an operator callback panicked; delivery goes on");
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::operator::ViewFrame;

    fn frame() -> ViewFrame {
        ViewFrame {
            width: 1,
            height: 1,
            data: vec![0; 4].into(),
            capture_time_us: None,
        }
    }

    fn frame_delivery() -> Delivery<(String, ViewFrame)> {
        Delivery::new(8, usize::MAX, |(_, frame)| frame.data.len(), |_| false)
    }

    #[test]
    fn frames_queued_for_an_output_no_longer_watched_are_dropped() {
        let delivery = frame_delivery();
        delivery.set(Arc::new(|_| {}));
        delivery.push(("scene".into(), frame()));
        delivery.push(("main_video".into(), frame()));
        delivery.push(("scene".into(), frame()));

        delivery.retain(|(track, _)| track == "main_video");

        delivery.with_queued(|items, bytes| {
            let tracks: Vec<&str> = items.iter().map(|(t, _)| t.as_str()).collect();
            assert_eq!(tracks, ["main_video"]);
            assert_eq!(bytes, 4);
        });
    }

    /// A `robot_status` listing `emitted` frames on the `scene` view, the
    /// newest two stamped 1000 and 1100, as dispatched and as read.
    #[test]
    fn frames_that_arrive_while_no_callback_is_set_never_reach_one_set_later() {
        let delivery = frame_delivery();
        delivery.push(("scene".into(), frame()));
        delivery.set(Arc::new(|_| {}));

        assert!(delivery.queue.lock().unwrap().items.is_empty());
    }

    #[test]
    fn frames_past_the_byte_budget_drop_the_oldest_but_keep_the_newest() {
        let delivery = Delivery::new(
            8,
            6,
            |(_, frame): &(String, ViewFrame)| frame.data.len(),
            |_| false,
        );
        delivery.set(Arc::new(|_| {}));
        for width in 1..=3 {
            delivery.push(("scene".into(), ViewFrame { width, ..frame() }));
        }
        let big = ViewFrame {
            width: 4,
            data: vec![0; 16].into(),
            ..frame()
        };
        delivery.push(("scene".into(), big));

        let queue = delivery.queue.lock().unwrap();
        let widths: Vec<u32> = queue.items.iter().map(|(_, f)| f.width).collect();
        assert_eq!(
            widths,
            [4],
            "a frame larger than the budget still waits, alone"
        );
        assert_eq!(queue.bytes, 16);
    }

    #[test]
    fn a_callback_that_panics_never_stops_delivery() {
        let delivery = Delivery::start(
            "test-delivery",
            8,
            usize::MAX,
            |(_, frame): &(String, ViewFrame)| frame.data.len(),
        );
        let (seen_tx, seen) = std::sync::mpsc::channel();
        let seen_tx = std::sync::Mutex::new(seen_tx);
        delivery.set(Arc::new(move |(_, f): (String, ViewFrame)| {
            if f.width == 1 {
                panic!("the first frame's callback panics");
            }
            seen_tx.lock().unwrap().send(f.width).unwrap();
        }));
        delivery.push(("scene".into(), frame()));
        delivery.push((
            "scene".into(),
            ViewFrame {
                width: 2,
                ..frame()
            },
        ));

        let wait = std::time::Duration::from_secs(5);
        assert_eq!(seen.recv_timeout(wait).unwrap(), 2);
        delivery.close();
    }
}
