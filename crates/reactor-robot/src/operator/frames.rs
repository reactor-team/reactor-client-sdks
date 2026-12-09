//! The frames of an operator's watched outputs: each view's frames matched to
//! their stamps and kept for the actions they join, and the threads that hand
//! frames, actions and episode boundaries to the operator's callbacks.

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Condvar, Mutex as SyncMutex};
use std::thread;

use futures::channel::mpsc::UnboundedReceiver;
use futures::executor::block_on;
use futures::StreamExt;
use reactor_core::events::ReactorEvent;
use reactor_core::protocol::session::TrackCapability;
use reactor_core::reactor::Reactor;

use super::*;
use crate::actions::PolicyMessage;
use crate::join::{join, FrameRing, JoinedActions};
use crate::view_stamps::{ViewMatcher, ViewStampsMessage, MAX_HELD_BYTES};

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
    /// For each view stamps message dispatched and not read yet, in order,
    /// the frames each watched view had received when it arrived, by the
    /// view's generation ([`View::generation`]).
    arrivals: SyncMutex<VecDeque<HashMap<u64, u64>>>,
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
    /// The generation the next view watched anew takes.
    next_generation: u64,
}

/// One watched camera's view: the stamps of its frames, and its recent frames.
pub(super) struct View {
    camera: String,
    /// Which watch of the camera this view is, unique among the operator's
    /// views: a view watched anew, a camera watched again after it was
    /// unwatched among them, takes a new one, as its matcher counts its
    /// frames from zero.
    generation: u64,
    matcher: ViewMatcher<ViewFrame>,
    ring: FrameRing<ViewFrame>,
}

impl View {
    /// Stamps the frames `matched`, keeps those with a stamp in the ring, and
    /// hands each, with the camera, to `delivery`.
    fn matched(
        &mut self,
        matched: Vec<(ViewFrame, Option<i64>)>,
        delivery: &Delivery<(String, ViewFrame)>,
    ) {
        for (mut frame, capture_time_us) in matched {
            frame.capture_time_us = capture_time_us;
            if let Some(stamp) = capture_time_us {
                self.ring.push(stamp, frame.clone());
            }
            delivery.push((self.camera.clone(), frame));
        }
    }
}

impl Frames {
    /// Starts the thread that reads the view stamps from `events`, a
    /// subscription to the core client, and the one that calls the callback.
    ///
    /// Each view stamps message is matched against the frames its views had
    /// received when the core client dispatched it, as the subscription's tap
    /// notes them, not when this thread reads it: frames that arrive in
    /// between never shift the stamps.
    pub(super) fn start(reactor: &Reactor, window_us: i64) -> Arc<Frames> {
        let frames = Frames::new(window_us);
        let tapped = Arc::downgrade(&frames);
        let events = reactor.subscribe_tapped(Box::new(move |event| {
            if let Some(frames) = tapped.upgrade() {
                frames.note_arrival(event);
            }
        }));
        let reader = Arc::clone(&frames);
        thread::Builder::new()
            .name("reactor-operator-view-stamps".into())
            .spawn(move || reader.read_stamps(events))
            .expect("failed to start the operator's view stamps thread");
        frames
    }

    /// The frames, with the threads that call the callbacks, and no view
    /// watched.
    fn new(window_us: i64) -> Arc<Frames> {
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
        Arc::new(Frames {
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
            arrivals: SyncMutex::default(),
        })
    }

    /// Matches the frames of `watched`, out of the model's `tracks`, from now
    /// on. A view watched before keeps its matcher and its frames; any other
    /// starts anew, with a generation of its own. Frames already queued for
    /// an output no longer watched are dropped.
    pub(super) fn watch(&self, tracks: &[TrackCapability], watched: &[String]) {
        let mut watching = self.watching.lock().unwrap();
        let mut views = std::mem::take(&mut watching.views);
        let mut outputs = Vec::new();
        for output in watched {
            match camera_of_view(tracks, output) {
                Some(camera) => {
                    let view = views.remove(output).unwrap_or_else(|| {
                        let generation = watching.next_generation;
                        watching.next_generation += 1;
                        View {
                            camera,
                            generation,
                            matcher: view_matcher(),
                            ring: FrameRing::new(self.window_us),
                        }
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

    /// A frame of `output`, as the transport decoded it.
    pub(super) fn receive(&self, output: &str, frame: ViewFrame) {
        let mut watching = self.watching.lock().unwrap();
        if let Some(view) = watching.views.get_mut(output) {
            let matched = view.matcher.frame(frame);
            view.matched(matched, &self.delivery);
        } else if watching.outputs.iter().any(|o| o == output) {
            self.delivery.push((output.to_string(), frame));
        }
    }

    /// The view stamps thread: one event at a time, until the core client is
    /// gone.
    ///
    /// The view stamps a message carries are taken first, so the frames they
    /// match are in the rings before the same message's actions are joined.
    fn read_stamps(&self, mut events: UnboundedReceiver<ReactorEvent>) {
        while let Some(event) = block_on(events.next()) {
            let ReactorEvent::Message(message) = event else {
                continue;
            };
            match ViewStampsMessage::parse(&message) {
                None => {}
                Some(Ok(message)) => self.stamps(&message),
                Some(Err(error)) => log::warn!("ignored the view stamps of a message: {error}"),
            }
            match EpisodeMessage::parse(&message) {
                None => {}
                Some(Ok(boundary)) => {
                    self.episodes.observe(&boundary);
                    self.actions.push(PolicyEvent::Episode(boundary));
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

    /// The tap: for a view stamps message, notes what each view had received
    /// as it is dispatched, by the view's generation.
    fn note_arrival(&self, event: &ReactorEvent) {
        let ReactorEvent::Message(message) = event else {
            return;
        };
        if !matches!(ViewStampsMessage::parse(message), Some(Ok(_))) {
            return;
        }
        let received = self
            .watching
            .lock()
            .unwrap()
            .views
            .values()
            .map(|view| (view.generation, view.matcher.received()))
            .collect();
        self.arrivals.lock().unwrap().push_back(received);
    }

    fn stamps(&self, message: &ViewStampsMessage) {
        // Noted by the tap for this message, which the reader takes in the
        // order they were dispatched.
        let arrived = self.arrivals.lock().unwrap().pop_front();
        let mut watching = self.watching.lock().unwrap();
        for view in watching.views.values_mut() {
            if let Some(stamps) = message.views.get(view.camera.as_str()) {
                // A session that started over stamps its captures anew: the
                // frames of the one before must join none of its actions.
                if view.matcher.starts_over(stamps) {
                    view.ring.clear();
                }
                // A view watched since the message arrived had received
                // none of its frames then: all came after it.
                let received = arrived
                    .as_ref()
                    .map(|a| a.get(&view.generation).copied().unwrap_or(0));
                let matched = view
                    .matcher
                    .stamps_as_of(stamps, message.observation_us, received);
                view.matched(matched, &self.delivery);
            }
        }
    }

    /// `actions`, with the frames of its observation out of each watched
    /// view's ring.
    fn join(&self, actions: crate::actions::Actions) -> JoinedActions {
        let watching = self.watching.lock().unwrap();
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

/// A matcher for one view, holding at most [`MAX_HELD_BYTES`] of its frames.
pub(super) fn view_matcher() -> ViewMatcher<ViewFrame> {
    ViewMatcher::with_byte_budget(MAX_HELD_BYTES, |frame| frame.data.len())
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
    use crate::operator::tests::track;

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
    fn a_matched_frame_shares_its_pixels_between_the_ring_and_the_delivery() {
        let delivery = frame_delivery();
        delivery.set(Arc::new(|_| {}));
        let mut view = View {
            camera: "scene".into(),
            generation: 0,
            matcher: ViewMatcher::new(),
            ring: FrameRing::new(DEFAULT_FRAME_WINDOW_US),
        };
        view.matched(vec![(frame(), Some(1_000))], &delivery);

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
    fn scene_status(emitted: u64) -> (ReactorEvent, ViewStampsMessage) {
        let message = serde_json::json!({"type": "robot_status", "data": {
            "view_emitted": {"scene": emitted},
            "view_stamps": {"scene": [1000, 1100]},
        }});
        let read = ViewStampsMessage::parse(&message).unwrap().unwrap();
        (ReactorEvent::Message(message), read)
    }

    fn scene_tracks() -> Vec<TrackCapability> {
        vec![
            track("scene", TrackKind::Video, TrackDirection::Sendonly),
            track("scene_view", TrackKind::Video, TrackDirection::Recvonly),
        ]
    }

    /// The stamps the `scene` view's ring holds a frame for, out of those
    /// the status lists.
    fn stamped(frames: &Frames) -> Vec<i64> {
        let watching = frames.watching.lock().unwrap();
        let ring = &watching.views["scene_view"].ring;
        [1000, 1100]
            .into_iter()
            .filter(|stamp| ring.get(*stamp).is_some())
            .collect()
    }

    #[test]
    fn a_view_first_watched_after_a_status_arrived_stamps_none_of_its_frames_by_it() {
        let frames = Frames::new(i64::MAX / 4);
        let (event, status) = scene_status(12);
        frames.note_arrival(&event);
        // Watched, and two frames received, before the status is read: they
        // are frames 12 and 13, not the 10 and 11 the status stamps.
        frames.watch(&scene_tracks(), &["scene_view".into()]);
        frames.receive("scene_view", frame());
        frames.receive("scene_view", frame());
        frames.stamps(&status);

        assert_eq!(stamped(&frames), Vec::<i64>::new());
    }

    #[test]
    fn a_view_watched_again_after_a_status_arrived_takes_no_count_of_the_one_before() {
        let frames = Frames::new(i64::MAX / 4);
        let watched = ["scene_view".to_string()];
        frames.watch(&scene_tracks(), &watched);
        for _ in 0..5 {
            frames.receive("scene_view", frame());
        }
        let (event, status) = scene_status(12);
        frames.note_arrival(&event);
        // Unwatched and watched again before the status is read: the new
        // view's two frames came after it, whatever the old one had.
        frames.watch(&scene_tracks(), &[]);
        frames.watch(&scene_tracks(), &watched);
        frames.receive("scene_view", frame());
        frames.receive("scene_view", frame());
        frames.stamps(&status);

        assert_eq!(stamped(&frames), Vec::<i64>::new());
    }

    #[test]
    fn frames_matched_while_no_callback_is_set_never_reach_one_set_later() {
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
