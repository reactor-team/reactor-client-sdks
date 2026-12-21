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
//! stamp of the capture each one shows, which the model sends in each view
//! frame's metadata, `{"capture_time_us": ...}`.
//!
//! The model's actions reach the callback set with [`Operator::on_actions`],
//! each joined to the frames of the capture its step observed, as
//! [`join`](crate::join) describes.
//!
//! An operator joins the session as [`OperatorConfig::role`],
//! [`OPERATOR_ROLE`] by default, a role that must not step the policy, and
//! sends only the commands the model's `joined` lists for that role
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
//!
//! [`Operator::episodes`] hands over each episode that starts, with its
//! actions, fed from the same ordered queue as the callbacks
//! ([`OperatorEpisodes`]).

use std::num::NonZeroUsize;
use std::sync::{Arc, Mutex as SyncMutex};

use futures::lock::Mutex;
use reactor_core::error::CoreError;
use reactor_core::protocol::session::{TrackCapability, TrackDirection, TrackKind};
use reactor_core::reactor::{ConnectOptions, Reactor, ReactorDeps, ReactorOptions};
use reactor_core::state::ReactorStatus;
use serde_json::Value;

use crate::episode::{
    self, Episode, EpisodeEnd, EpisodeEnded, EpisodeError, EpisodeMessage, EpisodeStart,
    EpisodeTracker,
};
use crate::join::{JoinedActions, DEFAULT_FRAME_WINDOW_US};
use crate::join_role::{self, send_allowed, CommandError, JoinError, Joined, OPERATOR_ROLE};
use crate::status::{RobotStatus, StatusDelivery};

mod delivery;
mod episodes;
mod frames;

pub use episodes::{EpisodesWaker, OperatorEpisode, OperatorEpisodes, Pulled};
use frames::Frames;

/// How many frames wait for the operator's callback. When one more arrives,
/// the oldest waiting is dropped.
pub const FRAME_DELIVERY_QUEUE: usize = 64;

/// The most bytes of frames that wait for [`Operator::on_frame`]'s callback;
/// past it, the oldest is dropped, as past [`FRAME_DELIVERY_QUEUE`].
pub const FRAME_DELIVERY_BYTES: usize = 128 * 1024 * 1024;

/// The key of the capture stamp in the metadata of a view frame.
pub const VIEW_STAMP_KEY: &str = "capture_time_us";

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
    /// The operator could not join the session as [`OperatorConfig::role`].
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
    /// [`Operator::receive_frame`]. Shared: the frame handed to
    /// [`Operator::on_frame`], the one a view keeps to join actions with and
    /// the one in [`JoinedActions`] hold one allocation, so cloning a frame
    /// never copies its pixels.
    pub data: Arc<[u8]>,
    /// For a camera's view, the stamp of the capture the frame shows,
    /// microseconds on the robot's clock, as the frame's metadata carries it.
    /// `None` for any other output, and for a frame whose metadata carries no
    /// stamp, as one the robot sent unstamped.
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
    ///
    /// It sets the memory the operator keeps: per watched view, about the
    /// window times the view's frame rate frames of its size, a 1080p BGRA
    /// view at 30 fps about 475 MiB for the default two seconds. A frame's
    /// pixels are held once, however many of the ring, the frame callback's
    /// queue and the joined actions hold the frame.
    pub frame_window_us: i64,
    /// The role the operator joins the session as, one of the model's roles.
    /// [`OPERATOR_ROLE`] by default. Whatever its name, the model's `joined`
    /// must not let the role step the policy, or the connect fails with
    /// [`JoinError::MustNotStep`].
    pub role: String,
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
            role: OPERATOR_ROLE.to_string(),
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

    /// Joins the session as `role` instead of [`OPERATOR_ROLE`]: a role of
    /// the model's that does not step the policy.
    pub fn with_role(mut self, role: impl Into<String>) -> Self {
        self.role = role.into();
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
    /// takes the role [`OperatorConfig::role`] in it.
    ///
    /// Nothing is watched yet: every output stays paused, so no media reaches
    /// the operator until [`Operator::watch`].
    ///
    /// The operator takes the session's generation mode, streamed or stepped,
    /// as the runtime reports it: it only observes, so how the policy runs is
    /// the robot's to choose.
    ///
    /// # Errors
    ///
    /// [`OperatorError::Core`] when the session is not found or not running,
    /// or the transport fails. [`OperatorError::Join`] when the model refused
    /// the operator's role or answered it with something this SDK cannot
    /// read, as a model that is no robot policy does. Either way the operator
    /// is disconnected again. [`OperatorError::Join`] with
    /// [`JoinError::EmptyRole`] when [`OperatorConfig::role`] is empty, before
    /// anything is sent; then nothing changes.
    pub async fn connect(&self) -> Result<(), OperatorError> {
        // A role no model can grant fails here, before the session is asked
        // for and before anything the operator holds changes.
        join_role::validate_role(&self.config.role)?;
        // Episodes are numbered per session: a new one starts unheard of.
        self.frames.episodes.reset();
        *self.frames.handed.lock().unwrap() = (0, 0);
        self.watched.lock().await.clear();
        self.frames.watch(&[], &[]);
        self.joined.lock().unwrap().take();
        let mut options = ConnectOptions::default();
        options.session_id = Some(self.config.session_id.clone());
        options.auto_resume_tracks = Some(false);
        options.adopt_session_generation = true;
        self.reactor.connect(options).await?;
        match join_role::join(&self.reactor, &self.config.role, false).await {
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
    /// once the session is no longer ready: after [`Operator::disconnect`], or
    /// when the transport is lost.
    pub fn joined(&self) -> Option<Joined> {
        join_role::current(&self.reactor, &self.joined)
    }

    /// The commands this operator may send with [`Operator::send_command`],
    /// as the model's `joined` lists them, without `join`. Empty while
    /// disconnected.
    pub fn commands(&self) -> Vec<String> {
        self.joined().map(|j| j.sendable()).unwrap_or_default()
    }

    /// Sends the command `command` with `data` to the model, and returns its
    /// reply, if it sent one.
    ///
    /// Only the commands [`Operator::commands`] lists are sent, and never
    /// `join` again: the operator keeps its role for the whole connection.
    ///
    /// # Errors
    ///
    /// [`CommandError::NotConnected`] before [`Operator::connect`] succeeds,
    /// after [`Operator::disconnect`], or once the transport is lost;
    /// [`CommandError::NotAllowed`] for a command the operator's role may not
    /// send, and nothing was sent;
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
    /// A view frame carries its stamp in its own metadata, so it is handed on
    /// as soon as it arrives, whatever frames were lost before it and
    /// whenever the operator joined.
    ///
    /// The callback runs on one thread of the SDK, never the caller's, in the
    /// order the frames arrived, one call at a time. Up to
    /// [`FRAME_DELIVERY_QUEUE`] frames, and [`FRAME_DELIVERY_BYTES`] of them,
    /// wait for it, and a frame that arrives past either drops the oldest, so
    /// a slow callback sees fewer frames, not older ones. Frames that arrive
    /// while no callback is set are dropped. A callback that panics is logged, and
    /// the next frame still reaches it.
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
    /// [`JoinedActions::missing`]. Outputs that are no camera's view are not
    /// joined.
    ///
    /// The frame of a capture travels on video, slower than the actions on
    /// the data channel, so it often arrives after them. Actions whose frame
    /// a watched view has not shown yet wait for it: they are handed over
    /// once each such view delivers that frame, which joins them, or a later
    /// frame or one with no stamp, which leaves the camera missing, since a
    /// view's stamps only increase. Nothing waits on a clock. A view no longer
    /// watched, a disconnect and a session lost hand them over at once. What
    /// the model sent after held actions, actions or episode boundaries,
    /// waits behind them, so the order stays the model's. Up to
    /// [`ACTIONS_DELIVERY_QUEUE`] events are held: past that, the oldest held
    /// actions are handed over with the cameras they wait for missing, so a
    /// view that stops showing frames holds no more.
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
    /// call at a time. Boundaries and actions are delivered in the order
    /// received from the model: an episode's start before its first chunk,
    /// but a chunk of an episode may still arrive after its end, so the end
    /// is not the last thing heard of that episode. A boundary is never
    /// dropped to make room for actions, and one
    /// that arrives while no callback is set is dropped; a malformed one is
    /// logged and never reaches the callback.
    ///
    /// An operator that joins while an episode runs hears its end, not its
    /// start. The callback may be set before [`Operator::connect`], and stays
    /// set across connections.
    pub fn on_episode(&self, callback: impl Fn(EpisodeMessage) + Send + Sync + 'static) {
        *self.frames.callbacks.episode.lock().unwrap() = Some(Arc::new(callback));
    }

    /// A stream of the episodes that start from this call on, each with its
    /// actions; see [`OperatorEpisodes`] for its rules.
    ///
    /// Each episode is handed over as it starts; its actions, those computed
    /// in it, in the order they arrived, until its end, which is then in
    /// [`OperatorEpisode::ended`]. Actions of no episode whose start the
    /// stream heard, such as those of an episode that ran when it was made,
    /// are left out. Each episode holds up to `maxsize` actions not taken
    /// yet, and drops the oldest when one more arrives. The stream holds up
    /// to `maxsize` episodes not taken yet: when one more starts, the oldest
    /// not taken is discarded with its actions. That one has always closed
    /// already; the episode running and the episodes taken are never
    /// discarded. The stream ends once
    /// the operator is dropped, and [`OperatorEpisodes::close`] ends it
    /// earlier.
    ///
    /// It is fed on the thread of [`Operator::on_actions`], from the queue
    /// that hands that callback the actions and [`Operator::on_episode`] the
    /// boundaries, whether those callbacks are set or not: it hears what they
    /// hear, in the same order.
    pub fn episodes(&self, maxsize: NonZeroUsize) -> OperatorEpisodes {
        self.frames.callbacks.episodes.open(maxsize, None)
    }

    /// As [`Operator::episodes`], with `waker` called each time something
    /// changed that a take on the stream, or on one of its episodes, may
    /// give ([`EpisodesWaker`]).
    pub fn episodes_with_waker(
        &self,
        maxsize: NonZeroUsize,
        waker: impl Fn() + Send + Sync + 'static,
    ) -> OperatorEpisodes {
        self.frames
            .callbacks
            .episodes
            .open(maxsize, Some(Arc::new(waker)))
    }

    /// Ends every stream of [`Operator::episodes`], as dropping the operator
    /// does: the episode running in each closes with no end, and each stream
    /// ends once it handed out the episodes it holds. A stream made after
    /// this starts ended. Idempotent.
    pub fn close_episodes(&self) {
        self.frames.callbacks.episodes.close_all();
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

    /// Ends the episode running, with `end`'s result and detail, and returns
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
    /// result it does not know (`invalid_episode`).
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
            None,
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
    /// it feeds the transport's events to [`Operator::reactor`], with the
    /// metadata the frame carried, empty when it carried none. A frame of an
    /// output that is not watched is dropped. A camera view's frame takes its
    /// stamp from its metadata's `capture_time_us`; metadata that is not a
    /// JSON object holding an integer there gives it no stamp.
    pub fn receive_frame(
        &self,
        output: &str,
        width: u32,
        height: u32,
        data: Vec<u8>,
        metadata: &[u8],
    ) {
        self.frames.receive(
            output,
            ViewFrame {
                width,
                height,
                data: data.into(),
                capture_time_us: None,
            },
            metadata,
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
        self.close_episodes();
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

    pub(super) fn track(name: &str, kind: TrackKind, direction: TrackDirection) -> TrackCapability {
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
