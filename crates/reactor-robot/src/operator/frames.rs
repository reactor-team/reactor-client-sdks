//! The frames of an operator's watched outputs: each view's frames, stamped as
//! their metadata says and kept for the actions they join, and the threads
//! that hand frames, actions and episode boundaries to the operator's
//! callbacks.

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Condvar, Mutex as SyncMutex};
use std::thread;

use futures::channel::mpsc::UnboundedReceiver;
use futures::executor::block_on;
use futures::StreamExt;
use reactor_core::events::ReactorEvent;
use reactor_core::protocol::session::TrackCapability;

use super::*;
use crate::actions::{as_integer, PolicyMessage};
use crate::join::{join, FrameRing, JoinedActions};

/// The frames of an operator's watched outputs: matched to their stamps, then
/// queued for the callback.
pub(super) struct Frames {
    watching: SyncMutex<Watching>,
    /// How far back the frames of each view are kept, in microseconds of
    /// capture time.
    window_us: i64,
    pub(super) delivery: Arc<Delivery<(String, ViewFrame)>>,
    /// The joined actions and the episode boundaries, in the order the model
    /// sent them, on their way to their callbacks.
    pub(super) actions: Arc<Delivery<PolicyEvent>>,
    pub(super) callbacks: Arc<PolicyCallbacks>,
    /// The episodes, as the operator heard them.
    pub(super) episodes: EpisodeTracker,
    /// The newest episode whose start, and the newest whose end, was handed
    /// to the callbacks: an operator that starts an episode hears its
    /// `episode_started` twice, as the reply and as the announcement, and
    /// the callbacks get it once.
    pub(super) handed: SyncMutex<(u64, u64)>,
}

/// What the operator hands to [`Operator::on_actions`] and
/// [`Operator::on_episode`], on one thread and in one order.
pub(super) enum PolicyEvent {
    Actions(JoinedActions),
    Episode(EpisodeMessage),
}

/// The callbacks [`PolicyEvent`]s are handed to.
#[derive(Default)]
pub(super) struct PolicyCallbacks {
    pub(super) actions: SyncMutex<Option<JoinedActionsCallback>>,
    pub(super) episode: SyncMutex<Option<EpisodeCallback>>,
}

impl PolicyCallbacks {
    fn call(&self, event: PolicyEvent) {
        // Taken out of the lock, so the callback may set another.
        match event {
            PolicyEvent::Actions(actions) => {
                let callback = self.actions.lock().unwrap().clone();
                if let Some(callback) = callback {
                    callback(actions);
                }
            }
            PolicyEvent::Episode(boundary) => {
                let callback = self.episode.lock().unwrap().clone();
                if let Some(callback) = callback {
                    callback(boundary);
                }
            }
        }
    }
}

/// What the operator watches, as the frames see it.
#[derive(Default)]
pub(super) struct Watching {
    /// Each watched view by its output.
    views: HashMap<String, View>,
    /// The watched outputs that are no camera's view.
    outputs: Vec<String>,
    /// The step of the newest actions joined, to tell a session that started
    /// over, whose steps count from 0 again.
    last_step: Option<u64>,
}

/// One watched camera's view, and its recent frames.
pub(super) struct View {
    camera: String,
    ring: FrameRing<ViewFrame>,
}

impl View {
    /// Keeps `frame` in the ring when it has a stamp, and hands it, with the
    /// camera, to `delivery`.
    fn arrived(&mut self, frame: ViewFrame, delivery: &Delivery<(String, ViewFrame)>) {
        if let Some(stamp) = frame.capture_time_us {
            self.ring.push(stamp, frame.clone());
        }
        delivery.push((self.camera.clone(), frame));
    }
}

impl Frames {
    /// Starts the thread that reads the model's actions from `events`, a
    /// subscription to the core client, and the ones that call the callbacks.
    pub(super) fn start(events: UnboundedReceiver<ReactorEvent>, window_us: i64) -> Arc<Frames> {
        let callbacks = Arc::new(PolicyCallbacks::default());
        let actions = Delivery::start_keeping(
            "reactor-operator-actions",
            ACTIONS_DELIVERY_QUEUE,
            usize::MAX,
            |_| 0,
            |event| matches!(event, PolicyEvent::Episode(_)),
        );
        let target = Arc::clone(&callbacks);
        actions.set(Arc::new(move |event| target.call(event)));
        let frames = Arc::new(Frames {
            watching: SyncMutex::default(),
            window_us,
            delivery: Delivery::start(
                "reactor-operator-frames",
                FRAME_DELIVERY_QUEUE,
                FRAME_DELIVERY_BYTES,
                |(_, frame)| frame.data.len(),
            ),
            actions,
            callbacks,
            episodes: EpisodeTracker::default(),
            handed: SyncMutex::new((0, 0)),
        });
        let reader = Arc::clone(&frames);
        thread::Builder::new()
            .name("reactor-operator-messages".into())
            .spawn(move || reader.read_messages(events))
            .expect("failed to start the operator's messages thread");
        frames
    }

    /// Delivers the frames of `watched`, out of the model's `tracks`, from now
    /// on. A view watched before keeps its frames; any other starts anew. Frames already queued for an output no longer watched are
    /// dropped.
    pub(super) fn watch(&self, tracks: &[TrackCapability], watched: &[String]) {
        let mut watching = self.watching.lock().unwrap();
        let mut views = std::mem::take(&mut watching.views);
        let mut outputs = Vec::new();
        for output in watched {
            match camera_of_view(tracks, output) {
                Some(camera) => {
                    let view = views.remove(output).unwrap_or_else(|| View {
                        camera,
                        ring: FrameRing::new(self.window_us),
                    });
                    watching.views.insert(output.clone(), view);
                }
                None => outputs.push(output.clone()),
            }
        }
        watching.outputs = outputs;
        let delivered: Vec<&str> = watching
            .views
            .values()
            .map(|view| view.camera.as_str())
            .chain(watching.outputs.iter().map(String::as_str))
            .collect();
        self.delivery
            .retain(|(track, _)| delivered.contains(&track.as_str()));
    }

    /// A frame of `output`, as the transport decoded it, with its metadata.
    pub(super) fn receive(&self, output: &str, mut frame: ViewFrame, metadata: &[u8]) {
        let mut watching = self.watching.lock().unwrap();
        if let Some(view) = watching.views.get_mut(output) {
            frame.capture_time_us = view_stamp(metadata);
            view.arrived(frame, &self.delivery);
        } else if watching.outputs.iter().any(|o| o == output) {
            self.delivery.push((output.to_string(), frame));
        }
    }

    /// The messages thread: one event at a time, until the core client is
    /// gone.
    fn read_messages(&self, mut events: UnboundedReceiver<ReactorEvent>) {
        while let Some(event) = block_on(events.next()) {
            let ReactorEvent::Message(message) = event else {
                continue;
            };
            match EpisodeMessage::parse(&message) {
                None => {}
                Some(Ok(boundary)) => {
                    self.episodes.observe(&boundary);
                    if self.first_heard(&boundary) {
                        self.actions.push(PolicyEvent::Episode(boundary));
                    }
                }
                Some(Err(error)) => {
                    log::warn!("refused an episode boundary from the policy: {error}")
                }
            }
            match PolicyMessage::parse(&message) {
                None => {}
                Some(Ok(PolicyMessage::Actions(actions))) => {
                    let joined = self.join(actions);
                    self.actions.push(PolicyEvent::Actions(joined));
                }
                Some(Ok(PolicyMessage::Failed(failed))) => log::warn!(
                    "the policy failed on step {} (capture {} us): {}",
                    failed.step,
                    failed.capture_time_us,
                    failed.reason
                ),
                Some(Err(error)) => log::warn!("refused a message from the policy: {error}"),
            }
        }
    }

    /// Whether `boundary` was not handed to the callbacks yet, noting it as
    /// handed.
    fn first_heard(&self, boundary: &EpisodeMessage) -> bool {
        let mut handed = self.handed.lock().unwrap();
        let newest = match boundary {
            EpisodeMessage::Started(_) => &mut handed.0,
            EpisodeMessage::Ended(_) => &mut handed.1,
        };
        if boundary.id() <= *newest {
            return false;
        }
        *newest = boundary.id();
        true
    }

    /// `actions`, with the frames of its observation out of each watched
    /// view's ring.
    ///
    /// A session that started over numbers its steps from 0 again and stamps
    /// its captures anew: actions whose step is not past the newest joined
    /// drop every view's frames first, so none of the session before joins
    /// them.
    fn join(&self, actions: crate::actions::Actions) -> JoinedActions {
        let mut watching = self.watching.lock().unwrap();
        if watching.last_step.is_some_and(|last| actions.step <= last) {
            for view in watching.views.values_mut() {
                view.ring.clear();
            }
        }
        watching.last_step = Some(actions.step);
        let (frames, missing) = join(
            actions.capture_time_us,
            watching
                .views
                .values()
                .map(|view| (view.camera.as_str(), &view.ring)),
        );
        JoinedActions {
            actions,
            frames,
            missing,
        }
    }
}

/// The camera whose view `output` is, if it is one: `<camera>_view` for a
/// camera of the model.
pub(super) fn camera_of_view(tracks: &[TrackCapability], output: &str) -> Option<String> {
    let camera = output.strip_suffix(VIEW_SUFFIX)?;
    tracks
        .iter()
        .any(|t| {
            t.name == camera
                && t.kind == TrackKind::Video
                && t.direction == TrackDirection::Sendonly
        })
        .then(|| camera.to_string())
}

/// The capture stamp a view frame's metadata carries, if it is a JSON object
/// with an integer `capture_time_us`.
fn view_stamp(metadata: &[u8]) -> Option<i64> {
    if metadata.is_empty() {
        return None;
    }
    let value: serde_json::Value = serde_json::from_slice(metadata).ok()?;
    value.get(VIEW_STAMP_KEY).and_then(as_integer)
}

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

pub(super) struct DeliveryQueue<T> {
    items: VecDeque<T>,
    /// The bytes of the items queued.
    bytes: usize,
    closed: bool,
}

impl<T: Send + 'static> Delivery<T> {
    /// A delivery with no thread, for [`Delivery::start_keeping`] and the
    /// tests.
    fn new(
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

    fn start(
        name: &str,
        capacity: usize,
        max_bytes: usize,
        bytes_of: fn(&T) -> usize,
    ) -> Arc<Delivery<T>> {
        Self::start_keeping(name, capacity, max_bytes, bytes_of, |_| false)
    }

    /// A delivery that never drops an item `keep` holds to, so that while the
    /// queue is full of those it grows past `capacity`.
    fn start_keeping(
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

    fn push(&self, item: T) {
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
    fn retain(&self, keep: impl Fn(&T) -> bool) {
        let mut queue = self.queue.lock().unwrap();
        queue.items.retain(keep);
        queue.bytes = queue.items.iter().map(self.bytes_of).sum();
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
    fn an_arrived_frame_shares_its_pixels_between_the_ring_and_the_delivery() {
        let delivery = frame_delivery();
        delivery.set(Arc::new(|_| {}));
        let mut view = View {
            camera: "scene".into(),
            ring: FrameRing::new(DEFAULT_FRAME_WINDOW_US),
        };
        view.arrived(
            ViewFrame {
                capture_time_us: Some(1_000),
                ..frame()
            },
            &delivery,
        );

        let kept = view.ring.get(1_000).expect("the stamped frame is kept");
        let queue = delivery.queue.lock().unwrap();
        let (_, delivered) = queue.items.front().expect("and delivered");
        assert!(Arc::ptr_eq(&kept.data, &delivered.data));
    }

    #[test]
    fn frames_queued_for_an_output_no_longer_watched_are_dropped() {
        let delivery = frame_delivery();
        delivery.set(Arc::new(|_| {}));
        delivery.push(("scene".into(), frame()));
        delivery.push(("main_video".into(), frame()));
        delivery.push(("scene".into(), frame()));

        delivery.retain(|(track, _)| track == "main_video");

        let queue = delivery.queue.lock().unwrap();
        let tracks: Vec<&str> = queue.items.iter().map(|(t, _)| t.as_str()).collect();
        assert_eq!(tracks, ["main_video"]);
        assert_eq!(queue.bytes, 4);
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
