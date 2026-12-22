//! The frames of an operator's watched outputs: each view's frames, stamped as
//! their metadata says and kept for the actions they join, and the frames,
//! actions and episode boundaries queued for the operator's callbacks, each on
//! a [`Delivery`] of its own.

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex as SyncMutex};
use std::thread;

use futures::channel::mpsc::UnboundedReceiver;
use futures::executor::block_on;
use futures::StreamExt;
use reactor_core::events::ReactorEvent;
use reactor_core::protocol::session::TrackCapability;
use reactor_core::state::ReactorStatus;

use super::delivery::Delivery;
use super::episodes::EpisodeStreams;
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

/// The callbacks [`PolicyEvent`]s are handed to, and the episode streams
/// they feed.
#[derive(Default)]
pub(super) struct PolicyCallbacks {
    pub(super) actions: SyncMutex<Option<JoinedActionsCallback>>,
    pub(super) episode: SyncMutex<Option<EpisodeCallback>>,
    /// The streams of [`Operator::episodes`], fed here, in the order the
    /// callbacks get the events.
    pub(super) episodes: Arc<EpisodeStreams>,
}

impl PolicyCallbacks {
    fn call(&self, event: PolicyEvent) {
        if self.episodes.any() {
            match &event {
                PolicyEvent::Actions(actions) => self.episodes.actions(actions),
                PolicyEvent::Episode(boundary) => self.episodes.boundary(boundary),
            }
        }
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
    /// Actions that wait for the frame of a watched camera, and every policy
    /// event the model sent after them, oldest first. See [`Frames::hold`].
    held: VecDeque<Held>,
}

/// A policy event that waits in [`Watching::held`].
enum Held {
    /// Actions, and the watched cameras whose view has not shown yet whether
    /// the frame of their capture will come.
    Actions {
        joined: JoinedActions,
        waiting: Vec<String>,
    },
    /// A boundary the model sent after actions that wait.
    Episode(EpisodeMessage),
}

/// The newest frame a view delivered, as far as joining actions is concerned.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
enum Newest {
    /// None since the view was watched, or since the session started over.
    #[default]
    Nothing,
    /// A frame stamped with this capture time.
    Stamped(i64),
    /// A frame with no stamp.
    Unstamped,
}

/// One watched camera's view, and its recent frames.
pub(super) struct View {
    camera: String,
    ring: FrameRing<ViewFrame>,
    newest: Newest,
}

impl View {
    fn new(camera: String, window_us: i64) -> View {
        View {
            camera,
            ring: FrameRing::new(window_us),
            newest: Newest::Nothing,
        }
    }

    /// Keeps `frame` in the ring when it has a stamp, notes it as the
    /// newest, and hands it, with the camera, to `delivery`.
    fn arrived(&mut self, frame: ViewFrame, delivery: &Delivery<(String, ViewFrame)>) {
        match frame.capture_time_us {
            Some(stamp) => {
                self.ring.push(stamp, frame.clone());
                self.newest = Newest::Stamped(stamp);
            }
            None => self.newest = Newest::Unstamped,
        }
        delivery.push((self.camera.clone(), frame));
    }

    /// Whether this view already showed what became of the frame of the
    /// capture stamped `capture_time_us`: a frame stamped with it or later,
    /// or one with no stamp. A view's stamps only increase, so after a later
    /// frame the one of `capture_time_us` never comes.
    fn settled(&self, capture_time_us: i64) -> bool {
        match self.newest {
            Newest::Nothing => false,
            Newest::Stamped(stamp) => stamp >= capture_time_us,
            Newest::Unstamped => true,
        }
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
                    let view = views
                        .remove(output)
                        .unwrap_or_else(|| View::new(camera, self.window_us));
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
        // A camera no longer watched shows nothing more: actions that wait
        // for its frame wait no longer.
        let cameras: Vec<String> = watching
            .views
            .values()
            .map(|view| view.camera.clone())
            .collect();
        for held in watching.held.iter_mut() {
            if let Held::Actions { waiting, .. } = held {
                waiting.retain(|camera| cameras.contains(camera));
            }
        }
        self.release(&mut watching);
    }

    /// A frame of `output`, as the transport decoded it, with its metadata.
    pub(super) fn receive(&self, output: &str, mut frame: ViewFrame, metadata: &[u8]) {
        let mut watching = self.watching.lock().unwrap();
        if let Some(view) = watching.views.get_mut(output) {
            frame.capture_time_us = view_stamp(metadata);
            let camera = view.camera.clone();
            view.arrived(frame.clone(), &self.delivery);
            if !watching.held.is_empty() {
                settle(&mut watching.held, &camera, &frame);
                self.release(&mut watching);
            }
        } else if watching.outputs.iter().any(|o| o == output) {
            self.delivery.push((output.to_string(), frame));
        }
    }

    /// Hands `event` to the callbacks, or holds it.
    ///
    /// Actions that a watched view has not settled wait for it: the frame of
    /// their capture may still be on its way, as the video track is slower
    /// than the data channel the actions came on. Every event after held
    /// actions waits behind them, so the callbacks get them in the order the
    /// model sent them. Nothing waits on a clock: held actions are handed
    /// over once each of their cameras has shown a frame of their capture, a
    /// later one or one with no stamp, or is no longer watched, or the
    /// session is lost; or once more than [`ACTIONS_DELIVERY_QUEUE`] events
    /// are held: the oldest actions then wait no longer, and go with the
    /// cameras they wait for missing, so a view that stops showing frames
    /// holds a bounded number of events.
    fn hold(&self, watching: &mut Watching, event: PolicyEvent) {
        let held = match event {
            PolicyEvent::Actions(joined) => {
                let capture = joined.actions.capture_time_us;
                let waiting: Vec<String> = joined
                    .missing
                    .iter()
                    .filter(|camera| {
                        watching
                            .views
                            .values()
                            .any(|view| &view.camera == *camera && !view.settled(capture))
                    })
                    .cloned()
                    .collect();
                if waiting.is_empty() && watching.held.is_empty() {
                    self.actions.push(PolicyEvent::Actions(joined));
                    return;
                }
                Held::Actions { joined, waiting }
            }
            PolicyEvent::Episode(boundary) => {
                if watching.held.is_empty() {
                    self.actions.push(PolicyEvent::Episode(boundary));
                    return;
                }
                Held::Episode(boundary)
            }
        };
        watching.held.push_back(held);
        while watching.held.len() > ACTIONS_DELIVERY_QUEUE {
            for held in watching.held.iter_mut() {
                if let Held::Actions { joined, waiting } = held {
                    if !waiting.is_empty() {
                        log::debug!(
                            "{} events wait for a frame of {waiting:?}; handing over the actions \
                             of step {} without it",
                            ACTIONS_DELIVERY_QUEUE + 1,
                            joined.actions.step
                        );
                        waiting.clear();
                        break;
                    }
                }
            }
            self.release(watching);
        }
    }

    /// Hands over the held events, oldest first, up to the first actions
    /// still waiting for a frame.
    fn release(&self, watching: &mut Watching) {
        while let Some(front) = watching.held.front() {
            if matches!(front, Held::Actions { waiting, .. } if !waiting.is_empty()) {
                return;
            }
            self.hand(watching.held.pop_front().expect("a front"));
        }
    }

    /// Hands over every held event, whatever it waits for.
    fn release_all(&self, watching: &mut Watching) {
        while let Some(held) = watching.held.pop_front() {
            self.hand(held);
        }
    }

    fn hand(&self, held: Held) {
        match held {
            Held::Actions { joined, .. } => self.actions.push(PolicyEvent::Actions(joined)),
            Held::Episode(boundary) => self.actions.push(PolicyEvent::Episode(boundary)),
        }
    }

    /// The messages thread: one event at a time, until the core client is
    /// gone.
    fn read_messages(&self, mut events: UnboundedReceiver<ReactorEvent>) {
        while let Some(event) = block_on(events.next()) {
            let message = match event {
                ReactorEvent::Message(message) => message,
                // A session lost shows no more frames: nothing waits for one.
                ReactorEvent::StatusChanged(status) if status != ReactorStatus::Ready => {
                    let mut watching = self.watching.lock().unwrap();
                    self.release_all(&mut watching);
                    continue;
                }
                _ => continue,
            };
            match EpisodeMessage::parse(&message) {
                None => {}
                Some(Ok(boundary)) => {
                    self.episodes.observe(&boundary);
                    if self.first_heard(&boundary) {
                        let mut watching = self.watching.lock().unwrap();
                        self.hold(&mut watching, PolicyEvent::Episode(boundary));
                    }
                }
                Some(Err(error)) => {
                    log::warn!("refused an episode boundary from the policy: {error}")
                }
            }
            match PolicyMessage::parse(&message) {
                None => {}
                Some(Ok(PolicyMessage::Actions(actions))) => {
                    // Under one lock: a frame that arrives between the two
                    // would go to the ring with nothing held to settle, and
                    // the actions would be handed over without it.
                    let mut watching = self.watching.lock().unwrap();
                    let joined = self.join(&mut watching, actions);
                    self.hold(&mut watching, PolicyEvent::Actions(joined));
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
    /// hand over what the session before held, and drop every view's frames
    /// first, so none of the session before joins them.
    fn join(&self, watching: &mut Watching, actions: crate::actions::Actions) -> JoinedActions {
        if watching.last_step.is_some_and(|last| actions.step <= last) {
            self.release_all(watching);
            for view in watching.views.values_mut() {
                view.ring.clear();
                view.newest = Newest::Nothing;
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

/// Settles `camera` in the held actions that wait for it, now that its view
/// delivered `frame`: the frame of their capture joins them; a later frame,
/// or one with no stamp, leaves the camera missing. Earlier frames settle
/// nothing.
fn settle(held: &mut VecDeque<Held>, camera: &str, frame: &ViewFrame) {
    for item in held.iter_mut() {
        let Held::Actions { joined, waiting } = item else {
            continue;
        };
        if !waiting.iter().any(|c| c == camera) {
            continue;
        }
        let capture = joined.actions.capture_time_us;
        match frame.capture_time_us {
            Some(stamp) if stamp < capture => continue,
            Some(stamp) if stamp == capture => {
                joined.frames.insert(camera.to_string(), frame.clone());
                joined.missing.retain(|c| c != camera);
            }
            _ => {}
        }
        waiting.retain(|c| c != camera);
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
        let mut view = View::new("scene".into(), DEFAULT_FRAME_WINDOW_US);
        view.arrived(
            ViewFrame {
                capture_time_us: Some(1_000),
                ..frame()
            },
            &delivery,
        );

        let kept = view.ring.get(1_000).expect("the stamped frame is kept");
        delivery.with_queued(|items, _| {
            let (_, delivered) = items.front().expect("and delivered");
            assert!(Arc::ptr_eq(&kept.data, &delivered.data));
        });
    }
}
