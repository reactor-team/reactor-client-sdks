//! The operator's side of a session: join a robot's running session and
//! watch what the model shows.
//!
//! An operator does not start a session. It joins one a [`Robot`](crate::Robot)
//! started, by its id, and watches some of the model's outputs. The runtime
//! starts every output paused, and the operator resumes only those it watches,
//! so it never pays for media it did not ask for.
//!
//! A model shows each camera it reads on an output of its own, the camera's
//! view, named `<camera>_view`. An operator names cameras by the robot's names
//! for them: watching `scene` resumes `scene_view`.
//!
//! The frames of what it watches reach the operator's callback, set with
//! [`Operator::on_frame`], under the robot's name for the camera and with the
//! stamp of the capture each one shows, matched as
//! [`view_stamps`](crate::view_stamps) describes.
//!
//! The model's actions reach the callback set with [`Operator::on_actions`],
//! each joined to the frames of the capture its step observed, as
//! [`join`](crate::join) describes.
//!
//! An operator joins the session as [`OPERATOR_ROLE`], and sends only the
//! commands the model's `joined` lists for that role
//! ([`join_role`](crate::join_role)).
//!
//! How the session goes reaches the callback set with
//! [`Operator::on_status`], as [`RobotStatus`].
//!
//! Each boundary of an episode, its start and its end, reaches the callback
//! set with [`Operator::on_episode`], on the same thread as the actions and in
//! the order the model sent them, so every chunk of an episode is handed over
//! after its start and before its end. An operator may start an episode with
//! [`Operator::start_episode`], and end the one running with
//! [`Operator::end_episode`], saying how it turned out; the robot hears that
//! end as it hears any other, and drops every chunk of the episode after it
//! ([`episode`](crate::episode)).

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Condvar, Mutex as SyncMutex};
use std::thread;

use futures::channel::mpsc::UnboundedReceiver;
use futures::executor::block_on;
use futures::lock::Mutex;
use futures::StreamExt;
use reactor_core::error::CoreError;
use reactor_core::events::ReactorEvent;
use reactor_core::protocol::session::{TrackCapability, TrackDirection, TrackKind};
use reactor_core::reactor::{ConnectOptions, Reactor, ReactorDeps, ReactorOptions};
use reactor_core::state::ReactorStatus;
use serde_json::Value;

use crate::actions::PolicyMessage;
use crate::episode::{
    self, Episode, EpisodeEnd, EpisodeEnded, EpisodeError, EpisodeMessage, EpisodeStart,
    EpisodeTracker,
};
use crate::join::{join, FrameRing, JoinedActions, DEFAULT_FRAME_WINDOW_US};
use crate::join_role::{self, send_allowed, CommandError, JoinError, Joined, OPERATOR_ROLE};
use crate::status::{RobotStatus, StatusDelivery};
use crate::view_stamps::{ViewMatcher, ViewStampsMessage, MAX_HELD_FRAMES};

/// How many matched frames wait for the operator's callback. When one more is
/// matched, the oldest waiting is dropped.
pub const FRAME_DELIVERY_QUEUE: usize = MAX_HELD_FRAMES;

/// How many joined actions wait for the operator's callback. When one more
/// arrives, the oldest waiting is dropped. Episode boundaries wait on the same
/// queue, and are never dropped.
pub const ACTIONS_DELIVERY_QUEUE: usize = 64;

/// The suffix of the output on which a model shows one of its cameras.
pub const VIEW_SUFFIX: &str = "_view";

/// The output on which a model shows `camera`: `<camera>_view`.
pub fn view_of(camera: &str) -> String {
    format!("{camera}{VIEW_SUFFIX}")
}

/// Why an [`Operator`] did not connect, or did not watch.
#[derive(Debug, thiserror::Error)]
pub enum OperatorError {
    /// The core client failed: the session, the transport, or a pause or
    /// resume on the control channel.
    #[error(transparent)]
    Core(#[from] CoreError),
    /// [`Operator::watch`] before [`Operator::connect`] succeeded, or once the
    /// session is no longer ready.
    #[error("the operator is not connected")]
    NotConnected,
    /// A name given to [`Operator::watch`] is neither a camera of the model
    /// with a view nor one of its outputs.
    #[error(
        "the model has no camera with a view and no output {name:?}; \
         its cameras with a view are {cameras:?} and its outputs {outputs:?}"
    )]
    UnknownTrack {
        /// The name that was asked for.
        name: String,
        /// The model's cameras that have a view.
        cameras: Vec<String>,
        /// The model's outputs.
        outputs: Vec<String>,
    },
    /// The operator could not join the session as [`OPERATOR_ROLE`].
    #[error(transparent)]
    Join(#[from] JoinError),
}

/// A frame of an output the operator watches, as [`Operator::on_frame`]
/// hands it over.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ViewFrame {
    /// Width in pixels.
    pub width: u32,
    /// Height in pixels.
    pub height: u32,
    /// The pixels, as the host's decoder gave them to
    /// [`Operator::receive_frame`].
    pub data: Vec<u8>,
    /// For a camera's view, the stamp of the capture the frame shows,
    /// microseconds on the robot's clock. `None` for any other output, for a
    /// frame the robot sent without a stamp, and for one whose stamp no
    /// message listed.
    pub capture_time_us: Option<i64>,
}

/// The callback the frames of watched outputs are handed to: the track, then
/// the frame.
pub type FrameCallback = Arc<dyn Fn(&str, ViewFrame) + Send + Sync + 'static>;

/// The callback the joined actions are handed to.
pub type JoinedActionsCallback = Arc<dyn Fn(JoinedActions) + Send + Sync + 'static>;

/// The callback the episode boundaries are handed to.
pub type EpisodeCallback = Arc<dyn Fn(EpisodeMessage) + Send + Sync + 'static>;

/// The configuration of an [`Operator`].
///
/// Built with [`OperatorConfig::new`], then adjusted with the `with_*`
/// methods. The token that authorizes joining the session is the host's
/// [`ReactorDeps::auth`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OperatorConfig {
    /// Base URL of the coordinator, or of a local runtime when `local` is set.
    pub api_url: String,
    /// The running session to join.
    pub session_id: String,
    /// Talk to a local runtime's HTTP API instead of the coordinator.
    pub local: bool,
    /// How far back, in microseconds of capture time, the frames of each
    /// watched view are kept to join actions to. Defaults to
    /// [`DEFAULT_FRAME_WINDOW_US`].
    pub frame_window_us: i64,
}

impl OperatorConfig {
    /// An operator of the session `session_id`, through the coordinator at
    /// `api_url`.
    pub fn new(api_url: impl Into<String>, session_id: impl Into<String>) -> Self {
        Self {
            api_url: api_url.into(),
            session_id: session_id.into(),
            local: false,
            frame_window_us: DEFAULT_FRAME_WINDOW_US,
        }
    }

    /// Keeps the frames of each watched view for `window_us` microseconds of
    /// capture time, to join actions to. An action whose capture is older than
    /// that, next to the newest frame of a view, finds no frame there.
    pub fn with_frame_window_us(mut self, window_us: i64) -> Self {
        self.frame_window_us = window_us;
        self
    }

    /// Talks to a local runtime (`true`) or to the coordinator (`false`).
    pub fn with_local(mut self, local: bool) -> Self {
        self.local = local;
        self
    }

    /// The options of the core client behind the operator.
    ///
    /// An operator joins a session and never creates one, so the model's name
    /// is never asked for. It resumes only what it watches, so
    /// `auto_resume_tracks` is off.
    pub(crate) fn reactor_options(&self) -> ReactorOptions {
        let mut options = ReactorOptions::new(&self.api_url, "");
        options.auto_resume_tracks = false;
        options.local = self.local;
        options
    }
}

/// An operator joined to a robot's session.
///
/// Created with [`Operator::new`] on the host's transport, then connected with
/// [`Operator::connect`]. The host feeds its transport's events to
/// [`Operator::reactor`], as with any core client, from before `connect` until
/// after [`Operator::disconnect`].
pub struct Operator {
    reactor: Arc<Reactor>,
    config: OperatorConfig,
    /// The outputs resumed by the last [`Operator::watch`], in the order the
    /// model declares them. Held across a whole watch, so two never interleave.
    watched: Mutex<Vec<String>>,
    /// The frames of the watched outputs, on their way to the callback.
    frames: Arc<Frames>,
    /// The model's answer to the operator's `join`, while connected.
    joined: SyncMutex<Option<Joined>>,
    /// The thread that hands the model's `robot_status` to the operator.
    status: StatusDelivery,
}

impl Operator {
    /// An operator that is not connected yet.
    ///
    /// # Panics
    ///
    /// When the operating system cannot start a thread, as
    /// [`std::thread::spawn`] does.
    pub fn new(deps: ReactorDeps, config: OperatorConfig) -> Self {
        let reactor = Arc::new(Reactor::new(deps, config.reactor_options()));
        let frames = Frames::start(reactor.subscribe(), config.frame_window_us);
        let status = StatusDelivery::start(reactor.subscribe());
        Self {
            reactor,
            config,
            watched: Mutex::new(Vec::new()),
            frames,
            joined: SyncMutex::new(None),
            status,
        }
    }

    /// The core client behind this operator, for the host to wire its
    /// transport to and to follow its events.
    pub fn reactor(&self) -> &Arc<Reactor> {
        &self.reactor
    }

    /// The configuration this operator was created with.
    pub fn config(&self) -> &OperatorConfig {
        &self.config
    }

    /// The session this operator is connected to, if any.
    pub fn session_id(&self) -> Option<String> {
        self.reactor.session_id()
    }

    /// Joins [`OperatorConfig::session_id`], waits until it is ready, and
    /// takes the role [`OPERATOR_ROLE`] in it.
    ///
    /// Nothing is watched yet: every output stays paused, so no media reaches
    /// the operator until [`Operator::watch`].
    ///
    /// # Errors
    ///
    /// [`OperatorError::Core`] when the session is not found or not running,
    /// or the transport fails. [`OperatorError::Join`] when the model refused
    /// the operator's role or answered it with something this SDK cannot
    /// read, as a model that is no robot policy does. Either way the operator
    /// is disconnected again.
    pub async fn connect(&self) -> Result<(), OperatorError> {
        // Episodes are numbered per session: a new one starts unheard of.
        self.frames.episodes.reset();
        self.watched.lock().await.clear();
        self.frames.watch(&[], &[]);
        self.joined.lock().unwrap().take();
        self.reactor
            .connect(ConnectOptions {
                session_id: Some(self.config.session_id.clone()),
                auto_resume_tracks: Some(false),
                ..Default::default()
            })
            .await?;
        match join_role::join(&self.reactor, OPERATOR_ROLE).await {
            Ok(joined) => {
                *self.joined.lock().unwrap() = Some(joined);
                Ok(())
            }
            Err(error) => {
                let _ = self.reactor.disconnect(false).await;
                Err(error.into())
            }
        }
    }

    /// The model's answer to this operator's `join`: its role, and the
    /// commands it may send. `None` until [`Operator::connect`] succeeds, and
    /// after [`Operator::disconnect`].
    pub fn joined(&self) -> Option<Joined> {
        self.joined.lock().unwrap().clone()
    }

    /// The commands this operator may send with [`Operator::send_command`],
    /// as the model's `joined` lists them. Empty while disconnected.
    pub fn commands(&self) -> Vec<String> {
        self.joined().map(|j| j.commands).unwrap_or_default()
    }

    /// Sends the command `command` with `data` to the model, and returns its
    /// reply, if it sent one.
    ///
    /// Only the commands [`Operator::commands`] lists are sent, and never
    /// `join` again: the operator keeps its role for the whole connection.
    ///
    /// # Errors
    ///
    /// [`CommandError::NotConnected`] before [`Operator::connect`] succeeds or
    /// after [`Operator::disconnect`]; [`CommandError::NotAllowed`] for a
    /// command the operator's role may not send, and nothing was sent;
    /// [`CommandError::Core`] when the request failed or the model refused
    /// the command.
    pub async fn send_command(
        &self,
        command: &str,
        data: Value,
    ) -> Result<Option<Value>, CommandError> {
        send_allowed(&self.reactor, self.joined(), command, data).await
    }

    /// Watches exactly the tracks `names`, and returns the outputs that are
    /// now resumed, in the order the model declares them.
    ///
    /// A name of one of the model's cameras watches its view,
    /// `<camera>_view`; any other name must be one of the model's outputs, and
    /// watches it. Every output the result does not list is paused, including
    /// those an earlier call watched; an empty `names` pauses everything.
    /// Outputs already in the state asked for are left alone.
    ///
    /// # Errors
    ///
    /// [`OperatorError::NotConnected`] before [`Operator::connect`] succeeds or
    /// once the session is no longer ready, and [`OperatorError::UnknownTrack`]
    /// for a name that is neither a camera with a view nor an output; either
    /// way no track changed. [`OperatorError::Core`] when a pause or a resume
    /// failed; the tracks before it changed, and [`Operator::watched`] says
    /// which are resumed.
    pub async fn watch<I, S>(&self, names: I) -> Result<Vec<String>, OperatorError>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        let names: Vec<String> = names.into_iter().map(|n| n.as_ref().to_string()).collect();
        let mut watched = self.watched.lock().await;
        if self.reactor.status() != ReactorStatus::Ready {
            return Err(OperatorError::NotConnected);
        }
        let tracks = self.reactor.tracks();
        let wanted = resolve_watch(&tracks, &names)?;
        let changed = self.change_watched(&mut watched, &wanted).await;
        if changed.is_ok() {
            *watched = wanted.clone();
        }
        self.frames.watch(&tracks, &watched);
        changed.map(|()| wanted)
    }

    /// Pauses what `watched` lists and `wanted` does not, then resumes what
    /// `wanted` lists and `watched` does not, keeping `watched` up to date.
    async fn change_watched(
        &self,
        watched: &mut Vec<String>,
        wanted: &[String],
    ) -> Result<(), OperatorError> {
        for name in watched.clone() {
            if !wanted.contains(&name) {
                self.reactor.pause_track(&name).await?;
                watched.retain(|w| *w != name);
            }
        }
        for name in wanted {
            if !watched.contains(name) {
                self.reactor.resume_track(name).await?;
                watched.push(name.clone());
            }
        }
        Ok(())
    }

    /// Sets the callback that receives the frames of the watched outputs,
    /// replacing the one set before.
    ///
    /// The callback is called with the track, then the frame: for a camera's
    /// view the track is the camera's name, however [`Operator::watch`] named
    /// it, and the frame carries the stamp of the capture it shows; for any other
    /// output, the output's name, and no stamp. An output not watched delivers
    /// nothing.
    ///
    /// A view frame carries no stamp of its own, so its stamp comes from the
    /// `actions` and `robot_status` messages, by the order the frames arrive
    /// in ([`view_stamps`](crate::view_stamps)); each frame waits for the next
    /// such message, and the stamps of one track keep increasing. Up to
    /// [`MAX_HELD_FRAMES`] frames of a view wait; beyond that, the oldest is
    /// dropped.
    ///
    /// The callback runs on one thread of the SDK, never the caller's, in the
    /// order the frames were matched, one call at a time. Up to
    /// [`FRAME_DELIVERY_QUEUE`] frames wait for it, and a frame matched
    /// while that many wait drops the oldest of them, so a slow callback sees
    /// fewer frames, not older ones. Frames matched while no callback is set
    /// are dropped.
    ///
    /// The callback may be set before [`Operator::connect`], and stays set
    /// across connections.
    pub fn on_frame(&self, callback: impl Fn(&str, ViewFrame) + Send + Sync + 'static) {
        self.frames
            .delivery
            .set(Arc::new(move |(track, frame): (String, ViewFrame)| {
                callback(&track, frame)
            }));
    }

    /// Sets the callback that receives the model's actions, each joined to
    /// the frames of the capture its step observed, replacing the one set
    /// before.
    ///
    /// For each watched camera's view, the frame stamped with the actions'
    /// `capture_time_us` is looked up among the recent frames of that view,
    /// those of the last [`OperatorConfig::frame_window_us`] of capture time:
    /// found, it is in [`JoinedActions::frames`] under the camera's name;
    /// lost, never arrived, unstamped or too old, the camera is in
    /// [`JoinedActions::missing`]. The frames of a view are those handed to
    /// [`Operator::on_frame`], matched to their stamps by the time the actions
    /// arrive. Outputs that are no camera's view are not joined.
    ///
    /// Every `actions` message is handed over, in the order they arrived; a
    /// malformed one, and every `actions_failed`, are logged and not handed
    /// on. The callback runs on one thread of the SDK, never the caller's, one
    /// call at a time. Up to [`ACTIONS_DELIVERY_QUEUE`] actions wait for it,
    /// and actions joined while that many wait drop the oldest of them.
    /// Actions joined while no callback is set are dropped.
    ///
    /// The callback may be set before [`Operator::connect`], and stays set
    /// across connections.
    pub fn on_actions(&self, callback: impl Fn(JoinedActions) + Send + Sync + 'static) {
        *self.frames.callbacks.actions.lock().unwrap() = Some(Arc::new(callback));
    }

    /// Sets the callback that receives the model's [`RobotStatus`],
    /// replacing the one set before.
    ///
    /// The model sends one right after the operator joins, whenever the
    /// session's state changes, about once a second while its policy runs,
    /// and in reply to each `get_robot_status` the operator sends. The
    /// callback runs on one thread of the SDK, never the caller's nor those
    /// of [`Operator::on_frame`] and [`Operator::on_actions`], once for each
    /// status, in the order they arrived, one call at a time. Statuses that
    /// arrive while no callback is set are dropped; a malformed one is logged
    /// and never reaches the callback.
    ///
    /// The callback may be set before [`Operator::connect`], and stays set
    /// across connections.
    pub fn on_status(&self, callback: impl Fn(RobotStatus) + Send + Sync + 'static) {
        self.status.set(Arc::new(callback));
    }

    /// Sets the callback that receives each boundary of an episode the model
    /// announces, its start and its end, replacing the one set before.
    ///
    /// The callback runs on the thread [`Operator::on_actions`] runs on, one
    /// call at a time, in the order the model sent the boundaries and the
    /// actions: an episode's start before its first chunk, its end after its
    /// last. A boundary is never dropped to make room for actions, and one
    /// that arrives while no callback is set is dropped; a malformed one is
    /// logged and never reaches the callback.
    ///
    /// An operator that joins while an episode runs hears its end, not its
    /// start. The callback may be set before [`Operator::connect`], and stays
    /// set across connections.
    pub fn on_episode(&self, callback: impl Fn(EpisodeMessage) + Send + Sync + 'static) {
        *self.frames.callbacks.episode.lock().unwrap() = Some(Arc::new(callback));
    }

    /// Starts an episode with `start`'s task, seed and metadata, and returns
    /// it as the model announced it.
    ///
    /// # Errors
    ///
    /// [`EpisodeError::Command`] before [`Operator::connect`] succeeds, when
    /// the operator's role may not send `start_episode`, or when the model
    /// refused it: while an episode already runs (`episode_running`), or for
    /// a field it cannot take (`invalid_episode`).
    /// [`EpisodeError::NotAnnounced`] and [`EpisodeError::Malformed`] when the
    /// model accepted it but did not announce the episode in a way this SDK
    /// can read.
    pub async fn start_episode(&self, start: &EpisodeStart) -> Result<Episode, EpisodeError> {
        episode::start(&self.reactor, self.joined(), &self.frames.episodes, start).await
    }

    /// Ends the episode running, with `end`'s outcome and reason, and returns
    /// how the model announced its end.
    ///
    /// Whichever episode runs is ended, whether this operator heard it start
    /// or not. The robot hears the end as it hears any other: it hands on no
    /// chunk of the episode after it. Returns `Ok(None)` when the model
    /// refused it because no episode runs.
    ///
    /// # Errors
    ///
    /// [`EpisodeError::Command`] before [`Operator::connect`] succeeds, when
    /// the operator's role may not send `end_episode`, or when the model
    /// refused it for another reason than no episode running, such as an
    /// outcome it does not know (`invalid_episode`).
    /// [`EpisodeError::NotAnnounced`] and [`EpisodeError::Malformed`] as
    /// [`Operator::start_episode`].
    pub async fn end_episode(
        &self,
        end: &EpisodeEnd,
    ) -> Result<Option<EpisodeEnded>, EpisodeError> {
        episode::end_running(
            &self.reactor,
            self.joined(),
            &self.frames.episodes,
            end.data(),
        )
        .await
    }

    /// The episode running, as the operator last heard from the model; `None`
    /// before one starts, once it ended, for a model without episodes, and
    /// for one that started before the operator joined.
    pub fn running_episode(&self) -> Option<u64> {
        self.frames.episodes.running()
    }

    /// Hands the operator a frame its transport decoded on the output
    /// `output`, in the order the frames of that output arrive.
    ///
    /// The host calls it for every decoded frame of the session's outputs, as
    /// it feeds the transport's events to [`Operator::reactor`]. A frame of an
    /// output that is not watched is dropped.
    pub fn receive_frame(&self, output: &str, width: u32, height: u32, data: Vec<u8>) {
        self.frames.receive(
            output,
            ViewFrame {
                width,
                height,
                data,
                capture_time_us: None,
            },
        );
    }

    /// The outputs this operator resumed, in the order the model declares
    /// them. Empty until [`Operator::watch`], and after a new connect.
    pub async fn watched(&self) -> Vec<String> {
        self.watched.lock().await.clone()
    }

    /// Leaves the session. The session goes on: the robot that started it
    /// ends it.
    pub async fn disconnect(&self) {
        self.watched.lock().await.clear();
        self.frames.watch(&[], &[]);
        self.joined.lock().unwrap().take();
        let _ = self.reactor.disconnect(false).await;
    }
}

impl Drop for Operator {
    fn drop(&mut self) {
        self.frames.delivery.close();
        self.frames.actions.close();
    }
}

/// The frames of an operator's watched outputs: matched to their stamps, then
/// queued for the callback.
struct Frames {
    watching: SyncMutex<Watching>,
    /// How far back the frames of each view are kept, in microseconds of
    /// capture time.
    window_us: i64,
    delivery: Arc<Delivery<(String, ViewFrame)>>,
    /// The joined actions and the episode boundaries, in the order the model
    /// sent them, on their way to their callbacks.
    actions: Arc<Delivery<PolicyEvent>>,
    callbacks: Arc<PolicyCallbacks>,
    /// The episodes, as the operator heard them.
    episodes: EpisodeTracker,
}

/// What the operator hands to [`Operator::on_actions`] and
/// [`Operator::on_episode`], on one thread and in one order.
enum PolicyEvent {
    Actions(JoinedActions),
    Episode(EpisodeMessage),
}

/// The callbacks [`PolicyEvent`]s are handed to.
#[derive(Default)]
struct PolicyCallbacks {
    actions: SyncMutex<Option<JoinedActionsCallback>>,
    episode: SyncMutex<Option<EpisodeCallback>>,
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
struct Watching {
    /// Each watched view by its output.
    views: HashMap<String, View>,
    /// The watched outputs that are no camera's view.
    outputs: Vec<String>,
}

/// One watched camera's view: the stamps of its frames, and its recent frames.
struct View {
    camera: String,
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
    fn start(events: UnboundedReceiver<ReactorEvent>, window_us: i64) -> Arc<Frames> {
        let callbacks = Arc::new(PolicyCallbacks::default());
        let actions = Delivery::start_keeping(
            "reactor-operator-actions",
            ACTIONS_DELIVERY_QUEUE,
            |event| matches!(event, PolicyEvent::Episode(_)),
        );
        let target = Arc::clone(&callbacks);
        actions.set(Arc::new(move |event| target.call(event)));
        let frames = Arc::new(Frames {
            watching: SyncMutex::default(),
            window_us,
            delivery: Delivery::start("reactor-operator-frames", FRAME_DELIVERY_QUEUE),
            actions,
            callbacks,
            episodes: EpisodeTracker::default(),
        });
        let reader = Arc::clone(&frames);
        thread::Builder::new()
            .name("reactor-operator-view-stamps".into())
            .spawn(move || reader.read_stamps(events))
            .expect("failed to start the operator's view stamps thread");
        frames
    }

    /// Matches the frames of `watched`, out of the model's `tracks`, from now
    /// on. A view watched before keeps its matcher and its frames; any other
    /// starts anew.
    fn watch(&self, tracks: &[TrackCapability], watched: &[String]) {
        let mut watching = self.watching.lock().unwrap();
        let mut views = std::mem::take(&mut watching.views);
        let mut outputs = Vec::new();
        for output in watched {
            match camera_of_view(tracks, output) {
                Some(camera) => {
                    let view = views.remove(output).unwrap_or_else(|| View {
                        camera,
                        matcher: ViewMatcher::new(),
                        ring: FrameRing::new(self.window_us),
                    });
                    watching.views.insert(output.clone(), view);
                }
                None => outputs.push(output.clone()),
            }
        }
        watching.outputs = outputs;
    }

    /// A frame of `output`, as the transport decoded it.
    fn receive(&self, output: &str, frame: ViewFrame) {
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

    fn stamps(&self, message: &ViewStampsMessage) {
        let mut watching = self.watching.lock().unwrap();
        for view in watching.views.values_mut() {
            if let Some(stamps) = message.views.get(view.camera.as_str()) {
                let matched = view.matcher.stamps(stamps, message.observation_us);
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
fn camera_of_view(tracks: &[TrackCapability], output: &str) -> Option<String> {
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

/// A callback a [`Delivery`] hands its items to.
type DeliveryCallback<T> = Arc<dyn Fn(T) + Send + Sync + 'static>;

/// Hands items to one of the operator's callbacks, on a thread of its own,
/// in the order they were pushed.
struct Delivery<T> {
    queue: SyncMutex<DeliveryQueue<T>>,
    ready: Condvar,
    /// The most items waiting; one more drops the oldest that `keep` lets go.
    capacity: usize,
    /// Whether an item must never be dropped to make room.
    keep: fn(&T) -> bool,
    callback: SyncMutex<Option<DeliveryCallback<T>>>,
}

struct DeliveryQueue<T> {
    items: VecDeque<T>,
    closed: bool,
}

impl<T: Send + 'static> Delivery<T> {
    fn start(name: &str, capacity: usize) -> Arc<Delivery<T>> {
        Self::start_keeping(name, capacity, |_| false)
    }

    /// A delivery that never drops an item `keep` holds to, so that while the
    /// queue is full of those it grows past `capacity`.
    fn start_keeping(name: &str, capacity: usize, keep: fn(&T) -> bool) -> Arc<Delivery<T>> {
        let delivery = Arc::new(Delivery {
            queue: SyncMutex::new(DeliveryQueue {
                items: VecDeque::new(),
                closed: false,
            }),
            ready: Condvar::new(),
            capacity,
            keep,
            callback: SyncMutex::new(None),
        });
        let thread = Arc::clone(&delivery);
        thread::Builder::new()
            .name(name.into())
            .spawn(move || thread.deliver())
            .unwrap_or_else(|e| panic!("failed to start the operator's thread {name}: {e}"));
        delivery
    }

    fn set(&self, callback: DeliveryCallback<T>) {
        *self.callback.lock().unwrap() = Some(callback);
    }

    fn push(&self, item: T) {
        let mut queue = self.queue.lock().unwrap();
        if queue.closed {
            return;
        }
        if queue.items.len() >= self.capacity {
            if let Some(oldest) = queue.items.iter().position(|item| !(self.keep)(item)) {
                queue.items.remove(oldest);
            }
        }
        queue.items.push_back(item);
        self.ready.notify_one();
    }

    fn close(&self) {
        let mut queue = self.queue.lock().unwrap();
        queue.closed = true;
        queue.items.clear();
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
                        break next;
                    }
                    queue = self.ready.wait(queue).unwrap();
                }
            };
            // Taken out of the lock, so the callback may set another.
            let current = self.callback.lock().unwrap().clone();
            if let Some(current) = current {
                current(item);
            }
        }
    }
}

/// The outputs to resume for `names`, in the order `tracks` declares them:
/// the view of each camera, and each output named as such.
fn resolve_watch(
    tracks: &[TrackCapability],
    names: &[String],
) -> Result<Vec<String>, OperatorError> {
    let outputs: Vec<&TrackCapability> = tracks
        .iter()
        .filter(|t| t.direction == TrackDirection::Recvonly)
        .collect();
    let is_output = |name: &str| outputs.iter().any(|t| t.name == name);
    let cameras_with_view = || -> Vec<String> {
        tracks
            .iter()
            .filter(|t| t.kind == TrackKind::Video && t.direction == TrackDirection::Sendonly)
            .map(|t| t.name.clone())
            .filter(|c| is_output(&view_of(c)))
            .collect()
    };
    let mut wanted = Vec::with_capacity(names.len());
    for name in names {
        let is_camera = tracks.iter().any(|t| {
            t.name == *name && t.kind == TrackKind::Video && t.direction == TrackDirection::Sendonly
        });
        let output = if is_camera {
            view_of(name)
        } else {
            name.clone()
        };
        if !is_output(&output) {
            return Err(OperatorError::UnknownTrack {
                name: name.clone(),
                cameras: cameras_with_view(),
                outputs: outputs.iter().map(|t| t.name.clone()).collect(),
            });
        }
        wanted.push(output);
    }
    Ok(outputs
        .iter()
        .map(|t| t.name.clone())
        .filter(|name| wanted.contains(name))
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn track(name: &str, kind: TrackKind, direction: TrackDirection) -> TrackCapability {
        TrackCapability {
            name: name.into(),
            kind,
            direction,
        }
    }

    /// Two cameras, of which only `scene` has a view, and two other outputs.
    fn contract() -> Vec<TrackCapability> {
        vec![
            track("scene", TrackKind::Video, TrackDirection::Sendonly),
            track("wrist", TrackKind::Video, TrackDirection::Sendonly),
            track("mic", TrackKind::Audio, TrackDirection::Sendonly),
            track("main_video", TrackKind::Video, TrackDirection::Recvonly),
            track("scene_view", TrackKind::Video, TrackDirection::Recvonly),
            track("main_audio", TrackKind::Audio, TrackDirection::Recvonly),
        ]
    }

    fn resolve(names: &[&str]) -> Result<Vec<String>, OperatorError> {
        let names: Vec<String> = names.iter().map(|n| n.to_string()).collect();
        resolve_watch(&contract(), &names)
    }

    #[test]
    fn a_camera_name_watches_its_view() {
        assert_eq!(resolve(&["scene"]).unwrap(), ["scene_view"]);
    }

    #[test]
    fn any_other_name_watches_that_output_in_contract_order() {
        assert_eq!(
            resolve(&["main_audio", "scene_view", "main_video"]).unwrap(),
            ["main_video", "scene_view", "main_audio"]
        );
    }

    #[test]
    fn a_camera_and_its_view_named_together_watch_it_once() {
        assert_eq!(resolve(&["scene", "scene_view"]).unwrap(), ["scene_view"]);
    }

    #[test]
    fn nothing_named_watches_nothing() {
        assert!(resolve(&[]).unwrap().is_empty());
    }

    #[test]
    fn a_camera_without_a_view_an_input_or_an_unknown_name_is_refused() {
        for name in ["wrist", "mic", "elbow", "wrist_view"] {
            match resolve(&["scene", name]) {
                Err(OperatorError::UnknownTrack {
                    name: refused,
                    cameras,
                    outputs,
                }) => {
                    assert_eq!(refused, name);
                    assert_eq!(cameras, ["scene"]);
                    assert_eq!(outputs, ["main_video", "scene_view", "main_audio"]);
                }
                other => panic!("{name}: expected UnknownTrack, got {other:?}"),
            }
        }
    }

    #[test]
    fn an_operator_joins_without_resuming_anything() {
        let options = OperatorConfig::new("http://localhost:8080", "sess_1")
            .with_local(true)
            .reactor_options();
        assert!(!options.auto_resume_tracks);
        assert!(options.local);
        assert_eq!(options.api_url, "http://localhost:8080");
    }
}
