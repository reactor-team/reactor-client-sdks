//! The robot's side of a session: connect, publish the cameras, capture,
//! send.
//!
//! A robot only sends. It publishes the model's camera inputs and resumes
//! none of the model's outputs, so the runtime, which starts every output
//! paused, never spends bandwidth on media the robot would throw away.
//!
//! A robot joins its session as [`ROBOT_ROLE`], and sends only the commands
//! the model's `joined` lists for that role ([`join_role`](crate::join_role)).
//!
//! As it connects, a robot measures the offset between its clock and the
//! runtime's and reports it, so the model's latency figures span both
//! ([`clock_offset`](crate::clock_offset)).
//!
//! A robot runs its attempts at a task as episodes, and never hands on a
//! chunk computed in an episode other than the one running
//! ([`episode`](crate::episode)).
//!
//! [`Robot::connect`] returns a [`RobotFuture`], to await or to block on, and
//! tries again until the session is ready
//! ([`future`](crate::future)).
//!
//! A robot runs its loop itself, with [`Robot::capture`] and [`Robot::send`],
//! or has the SDK run it at a fixed rate with [`Robot::start`]
//! ([`run`](crate::run)), reading the cameras and the state it registered
//! with [`Robot::camera`] and [`Robot::state`]. The model's fields it sets
//! with [`Robot::set`] are sent at every connect
//! ([`registry`](crate::registry)).
//!
//! A robot left without fresh actions holds, and hears why once per hold
//! with [`Robot::on_hold`] ([`hold`](crate::hold)).
//!
//! A robot that loses its connection reconnects on its own, with a backoff,
//! joins again, sets its fields again and publishes its cameras again, while
//! [`Robot::keep_connected`] runs; it hears each step with
//! [`Robot::on_connection`] ([`reconnect`](crate::reconnect)).

use std::future::Future;
use std::ops::ControlFlow;
use std::path::Path;
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;

use futures::channel::mpsc::UnboundedReceiver;
use futures::future::{select, Either};
use futures::StreamExt;
use reactor_core::backoff::PollConfig;
use reactor_core::error::CoreError;
use reactor_core::events::ReactorEvent;
use reactor_core::protocol::session::{TrackCapability, TrackDirection, TrackKind};
use reactor_core::reactor::{ConnectOptions, Reactor, ReactorDeps};
use reactor_core::state::ReactorStatus;
use reactor_core::{SharedAuth, SharedHttp, SharedPeer, SharedPlatform};
use serde_json::Value;

use crate::actions::{Actions, ActionsDelivery};
use crate::capture::{Capture, CaptureError, Image};
use crate::clock::Clock;
use crate::clock_offset::{self, ClockOffset, ClockOffsetError, CLOCK_OFFSET, OFFSET_ROUNDS};
use crate::config::{Mode, RobotConfig};
use crate::episode::{self, Episode, EpisodeEnded, EpisodeError, EpisodeResult, EpisodeStart};
use crate::execute::{ActionRow, Executor, PlaybackStats};
use crate::executed::{send_executed, ExecutedError, ExecutedReport};
use crate::future::{CancelToken, FutureError, RobotFuture};
use crate::hold::{Hold, HoldMonitor};
use crate::join_role::{join, send_allowed, CommandError, JoinError, Joined, ROBOT_ROLE};
use crate::pending::PendingActions;
use crate::reconnect::{ConnectionDelivery, ConnectionEvent, ConnectionState, Link};
use crate::registry::{set_command, set_data, CameraMismatch, Registry, SetError};
use crate::results::{EpisodeRecording, EpisodeStep, ResultsError, StepResults};
use crate::run::{self, CameraFrame, Readers, RunError, RunHandle, RunStats};
use crate::send::{send_observe, CameraSendStats, FrameQueues, FrameSink, SendError};
use crate::status::{RobotStatus, StatusDelivery, GET_ROBOT_STATUS};
use crate::stepped::{deliver_step_actions, Slotted, StepStats, Stepper};

/// Why a [`Robot`] did not connect.
///
/// A robot that failed to connect is disconnected again, and may connect
/// anew.
#[derive(Debug, thiserror::Error)]
pub enum RobotError {
    /// The core client failed: the session, the transport or a publish.
    #[error(transparent)]
    Core(#[from] CoreError),
    /// A camera in [`RobotConfig::cameras`], or one with a reader
    /// ([`Robot::camera`]), is not a video input of the model.
    #[error("the model has no camera {camera:?}; its cameras are {available:?}")]
    UnknownCamera {
        /// The camera that was asked for.
        camera: String,
        /// The video inputs the model declares.
        available: Vec<String>,
    },
    /// A camera with a reader ([`Robot::camera`]) is a video input of the
    /// model that [`RobotConfig::cameras`] leaves out, so the robot does not
    /// publish it.
    #[error(
        "camera {camera:?} has a reader, but the robot does not publish it; it publishes \
         {published:?}: add it to the cameras to publish"
    )]
    CameraNotPublished {
        /// The camera with a reader.
        camera: String,
        /// The cameras the robot publishes.
        published: Vec<String>,
    },
    /// A field set with [`Robot::set`] could not be set as the robot
    /// connected: the robot's role may not send its `set_<field>`, as for a
    /// field the model does not have, or the model refused it.
    #[error(transparent)]
    Set(#[from] SetError),
    /// The robot could not join its session as [`ROBOT_ROLE`].
    #[error(transparent)]
    Join(#[from] JoinError),
    /// The connect was cancelled, its outcome was already taken, or a wait
    /// on it timed out: see [`FutureError`].
    #[error(transparent)]
    Future(#[from] FutureError),
}

impl RobotError {
    /// Whether connecting again could succeed: a failure of the moment (the
    /// network, a timeout, a server error, a transport that dropped), as
    /// [`CoreError::recoverable`] tells, whether it came from the session or
    /// from the robot's `join`.
    pub fn recoverable(&self) -> bool {
        match self {
            RobotError::Core(error) | RobotError::Join(JoinError::Core(error)) => {
                error.recoverable()
            }
            RobotError::Set(error) => error.recoverable(),
            _ => false,
        }
    }

    /// How long the server asked to wait before trying again, if it did.
    fn retry_after(&self) -> Option<Duration> {
        let error = match self {
            RobotError::Core(error) | RobotError::Join(JoinError::Core(error)) => error,
            _ => return None,
        };
        let ms = error.retry_after_ms()?;
        (ms.is_finite() && ms >= 0.0).then(|| Duration::from_secs_f64(ms / 1000.0))
    }
}

/// Why [`Robot::send_observation`] sent nothing, or not all of it.
#[derive(Debug, thiserror::Error)]
pub enum SendObservationError {
    /// A frame or the state was refused while building the capture; nothing
    /// was sent.
    #[error(transparent)]
    Capture(#[from] CaptureError),
    /// [`Robot::send`] failed; see [`SendError`] for what was sent.
    #[error(transparent)]
    Send(#[from] SendError),
}

/// How [`Robot::connect`] spaces its attempts after a failure it may retry,
/// when the server did not say how long to wait: 500 ms, doubling up to 10 s.
pub const CONNECT_RETRY: PollConfig = PollConfig {
    initial: Duration::from_millis(500),
    max: Duration::from_secs(10),
    multiplier: 2.0,
    max_attempts: u32::MAX,
};

/// A robot connected to a policy model.
///
/// Created with [`Robot::new`] on the host's transport, kept in an [`Arc`],
/// then connected with [`Robot::connect`]. The host feeds its transport's
/// events to [`Robot::reactor`], as with any core client, from before
/// `connect` until after [`Robot::disconnect`].
pub struct Robot {
    reactor: Arc<Reactor>,
    peer: SharedPeer,
    config: RobotConfig,
    clock: Clock,
    /// One send queue per published camera, while connected.
    queues: Mutex<Option<FrameQueues>>,
    /// The thread that hands the policy's actions to the robot.
    actions: ActionsDelivery,
    /// The model's answer to the robot's `join`, while connected; shared
    /// with what reports each chunk [`Robot::execute`] played.
    joined: Arc<Mutex<Option<Joined>>>,
    /// The thread that hands the model's `robot_status` to the robot.
    status: StatusDelivery,
    /// The clock offset last reported to the model, while connected.
    clock_offset: Mutex<Option<ClockOffset>>,
    /// What reads the step results of its sessions.
    http: SharedHttp,
    auth: SharedAuth,
    platform: SharedPlatform,
    /// The newest session the robot connected to, and the cameras it
    /// published there: kept once it disconnects, as its step results are.
    last_session: Mutex<Option<(String, Vec<String>)>>,
    /// The readers [`Robot::start`] asks at each tick, and the fields sent at
    /// every connect.
    registry: Mutex<Registry>,
    /// The run [`Robot::start`] started last.
    run: Mutex<Option<RunHandle>>,
    /// What plays the actions on the robot's clock, once
    /// [`Robot::execute`] set a callback.
    executor: Mutex<Option<Arc<Executor>>>,
    /// When the robot holds, and the callback that hears of it.
    holds: Arc<HoldMonitor>,
    /// The callback that hears of each step of the robot's connection.
    connection: ConnectionDelivery,
    /// Whether the robot wants its connection, and the reconnect running.
    link: Link,
    /// In [`Mode::Stepped`], the step in flight and the capture waiting for
    /// it.
    stepper: Stepper,
}

impl Robot {
    /// A robot that is not connected yet.
    pub fn new(deps: ReactorDeps, config: RobotConfig) -> Self {
        let peer = deps.peer.clone();
        let (http, auth, platform) = (deps.http.clone(), deps.auth.clone(), deps.platform.clone());
        let reactor = Arc::new(Reactor::new(deps, config.reactor_options()));
        let clock = Clock::new();
        let holds = Arc::new(HoldMonitor::start(clock, config.action_timeout_ms));
        let actions = ActionsDelivery::start(reactor.subscribe(), Arc::downgrade(&holds));
        let status = StatusDelivery::start(reactor.subscribe());
        Self {
            reactor,
            peer,
            config,
            clock,
            queues: Mutex::new(None),
            actions,
            joined: Arc::new(Mutex::new(None)),
            status,
            clock_offset: Mutex::new(None),
            http,
            auth,
            platform,
            last_session: Mutex::new(None),
            registry: Mutex::new(Registry::new()),
            run: Mutex::new(None),
            executor: Mutex::new(None),
            holds,
            connection: ConnectionDelivery::start(),
            link: Link::default(),
            stepper: Stepper::new(),
        }
    }

    /// The core client behind this robot, for the host to wire its transport
    /// to and to follow its events.
    pub fn reactor(&self) -> &Arc<Reactor> {
        &self.reactor
    }

    /// The configuration this robot was created with.
    pub fn config(&self) -> &RobotConfig {
        &self.config
    }

    /// The clock every capture of this robot is stamped from.
    pub fn clock(&self) -> Clock {
        self.clock
    }

    /// Starts a capture, stamped now on [`Robot::clock`].
    pub fn capture(&self) -> Capture {
        Capture::new(&self.clock)
    }

    /// The cameras this robot published, in the order the model declares
    /// them. Empty until [`Robot::connect`] succeeds, and after
    /// [`Robot::disconnect`].
    pub fn cameras(&self) -> Vec<String> {
        self.queues
            .lock()
            .unwrap()
            .as_ref()
            .map(FrameQueues::cameras)
            .unwrap_or_default()
    }

    /// Sends `capture` to the model, without waiting.
    ///
    /// Each frame is queued for its camera's encoder, stamped with its
    /// `capture_time_us` as the frame's own capture time, never in its
    /// metadata. The state, if the capture has one, goes on the data channel
    /// as `observe {capture_time_us, state}` with the capture's stamp. The
    /// model pairs the two by that stamp.
    ///
    /// Never blocks on an encoder: each camera holds at most
    /// [`FRAME_QUEUE_DEPTH`](crate::send::FRAME_QUEUE_DEPTH) frames, and a
    /// frame sent to a full queue drops the oldest one waiting, counted in
    /// [`Robot::send_stats`].
    ///
    /// In [`Mode::Stepped`] the capture is one step request instead: its
    /// frames, stamped as above, and its state as the request's `observe`
    /// call. At most one step is in flight: a capture sent meanwhile waits in
    /// a slot of one, and replaces, unsent, one already waiting there; with a
    /// model whose history is above 1, the frames of the captures replaced
    /// since the last request nearest the instants of its window go with the
    /// next request, in stamp order; the
    /// steps run on [`Robot::keep_stepping`], and [`Robot::step_stats`]
    /// counts them ([`stepped`](crate::stepped)). Never waits either.
    ///
    /// Returns the [`PendingActions`] of the capture: the first actions the
    /// policy computes from it, to await, to block on with
    /// [`PendingActions::result`], or to drop when the robot takes its
    /// actions from [`Robot::on_actions`] instead. Those actions reach that
    /// callback all the same. A capture the model never steps on, as it
    /// skips older ones for the newest, is told so once a newer capture is
    /// answered; see [`pending`](crate::pending).
    ///
    /// # Errors
    ///
    /// [`SendError::NotConnected`] before [`Robot::connect`] succeeds or once
    /// the session is no longer ready, and [`SendError::UnknownCamera`] for a
    /// frame of a camera the robot did not publish; either way nothing of the
    /// capture was sent. [`SendError::Core`] when the data channel refused the
    /// state; the frames were queued all the same.
    pub fn send(&self, capture: Capture) -> Result<PendingActions, SendError> {
        let guard = self.queues.lock().unwrap();
        let queues = match guard.as_ref() {
            Some(queues) if self.reactor.status() == ReactorStatus::Ready => queues,
            _ => return Err(SendError::NotConnected),
        };
        if let Some(frame) = capture.frames().iter().find(|f| !queues.has(&f.track)) {
            return Err(SendError::UnknownCamera {
                camera: frame.track.clone(),
                published: queues.cameras(),
            });
        }
        let capture_time_us = capture.capture_time_us();
        // Noted before anything leaves, so no answer can come first.
        let pending = self.actions.pending().register(capture_time_us);
        if self.config.mode == Mode::Stepped {
            drop(guard);
            self.holds.sent();
            let slotted = self.stepper.submit(capture);
            if let Slotted::Replaced {
                replaced_capture_time_us,
            } = slotted
            {
                log::debug!(
                    "capture {replaced_capture_time_us} us replaced in the step slot by capture \
                     {capture_time_us} us"
                );
            }
            return Ok(pending);
        }
        let (frames, state) = capture.into_parts();
        for frame in frames {
            queues.enqueue(frame);
        }
        drop(guard);
        self.holds.sent();
        if let Some(state) = state {
            send_observe(&self.peer, capture_time_us, &state)?;
        }
        Ok(pending)
    }

    /// Sends one observation: the frames of `frames`, by camera, and `state`,
    /// as one capture stamped now on [`Robot::clock`].
    ///
    /// A shortcut over [`Robot::capture`], [`Capture::frame`],
    /// [`Capture::state`] and [`Robot::send`], with nothing of its own: it
    /// sends exactly what those would, never waits, and returns the same
    /// [`PendingActions`]. A camera stamped in hardware needs
    /// [`Capture::frame_at`], so a capture of its own.
    ///
    /// # Errors
    ///
    /// [`SendObservationError::Capture`] when a frame or the state is refused,
    /// as [`Capture::frame`] and [`Capture::state`] refuse them; nothing was
    /// sent. [`SendObservationError::Send`] with the errors of
    /// [`Robot::send`].
    pub fn send_observation<'a>(
        &self,
        frames: impl IntoIterator<Item = (&'a str, Image<'a>)>,
        state: Option<Value>,
    ) -> Result<PendingActions, SendObservationError> {
        let mut capture = self.capture();
        for (camera, image) in frames {
            capture.frame(camera, image)?;
        }
        if let Some(state) = state {
            capture.state(state)?;
        }
        Ok(self.send(capture)?)
    }

    /// Sets the readers [`Robot::start`] asks at each tick, replacing those
    /// set before. A run already started keeps the readers it started with.
    #[doc(hidden)]
    pub fn set_readers(&self, readers: Readers) {
        self.registry.lock().unwrap().set_readers(readers);
    }

    /// Reads camera `name` with `reader` at each tick of [`Robot::start`],
    /// replacing the reader it had.
    ///
    /// `reader` returns the camera's newest frame, or `None` when it has none
    /// this tick; it runs on a thread of its own, one read at a time, within
    /// half a period ([`run`](crate::run)). May be called before
    /// [`Robot::connect`] or after; a run already started keeps the readers
    /// it started with.
    ///
    /// `name` is checked as the robot connects, and as a run starts: a
    /// camera the model does not declare, or that the robot does not publish,
    /// fails [`Robot::connect`] with [`RobotError::UnknownCamera`] or
    /// [`RobotError::CameraNotPublished`].
    pub fn camera(&self, name: &str, reader: impl FnMut() -> Option<CameraFrame> + Send + 'static) {
        self.registry
            .lock()
            .unwrap()
            .readers_mut()
            .camera(name, reader);
    }

    /// [`Robot::camera`] with a reader that may fail: a read that fails is
    /// logged with its reason and counted in
    /// [`ReaderStats::failed`](crate::run::ReaderStats::failed).
    pub fn try_camera(
        &self,
        name: &str,
        reader: impl FnMut() -> Result<Option<CameraFrame>, String> + Send + 'static,
    ) {
        self.registry
            .lock()
            .unwrap()
            .readers_mut()
            .try_camera(name, reader);
    }

    /// Reads the robot's state with `reader` at each tick of
    /// [`Robot::start`], replacing the reader it had.
    ///
    /// `reader` returns the state as a JSON object, or `None` when it has none
    /// this tick; it runs as a camera's reader does ([`Robot::camera`]).
    pub fn state(&self, reader: impl FnMut() -> Option<Value> + Send + 'static) {
        self.registry.lock().unwrap().readers_mut().state(reader);
    }

    /// [`Robot::state`] with a reader that may fail, as
    /// [`Robot::try_camera`].
    pub fn try_state(
        &self,
        reader: impl FnMut() -> Result<Option<Value>, String> + Send + 'static,
    ) {
        self.registry
            .lock()
            .unwrap()
            .readers_mut()
            .try_state(reader);
    }

    /// The cameras with a reader, in the order they were first given one.
    pub fn reader_cameras(&self) -> Vec<String> {
        self.registry.lock().unwrap().readers().cameras()
    }

    /// Sets `fields` of the model: each as its `set_<field>` command, with
    /// `{<field>: value}`; returns a [`RobotFuture`] that ends once the model
    /// took them.
    ///
    /// The fields are recorded at once, each replacing the value it had, and
    /// all of them are sent again at every [`Robot::connect`], once the robot
    /// joined and before its cameras are published. While connected, those
    /// given here are also sent now, in order, one after the other; while
    /// not, the future ends at once and they wait for the connect.
    ///
    /// # Errors
    ///
    /// [`SetError::EmptyName`] for a field with no name, and nothing is
    /// recorded. [`SetError::Command`] for the first field the robot's role
    /// may not set, as for a field the model does not have, or that the model
    /// refused; the fields after it are not sent now, and all of them stay
    /// recorded, so the next connect fails on that field the same way.
    pub fn set<I, K>(self: &Arc<Self>, fields: I) -> RobotFuture<(), SetError>
    where
        I: IntoIterator<Item = (K, Value)>,
        K: Into<String>,
    {
        let recorded = self.registry.lock().unwrap().set(fields);
        let robot = Arc::clone(self);
        RobotFuture::new(move |_cancel| async move {
            let fields = recorded?;
            match robot.joined() {
                Some(joined) => robot.send_fields(joined, fields).await,
                None => Ok(()),
            }
        })
    }

    /// The fields set with [`Robot::set`], in the order each was first set,
    /// with its newest value: what every connect sends.
    pub fn fields(&self) -> Vec<(String, Value)> {
        self.registry.lock().unwrap().fields()
    }

    /// Sends `fields`, one after the other, as `joined` lets the robot.
    async fn send_fields(
        &self,
        joined: Joined,
        fields: Vec<(String, Value)>,
    ) -> Result<(), SetError> {
        for (field, value) in fields {
            let data = set_data(&field, &value);
            send_allowed(
                &self.reactor,
                Some(joined.clone()),
                &set_command(&field),
                data,
            )
            .await
            .map_err(|source| SetError::Command { field, source })?;
        }
        Ok(())
    }

    /// The rate the model's session states, in ticks a second, if it does:
    /// what [`Robot::start`] runs at when given no `hz`.
    pub fn model_hz(&self) -> Option<f64> {
        self.reactor.capabilities().and_then(|c| c.emission_fps)
    }

    /// Starts the robot's loop on a thread of the SDK, and returns at once
    /// with its [`RunHandle`].
    ///
    /// At `hz` ticks a second, or the model's rate ([`Robot::model_hz`])
    /// when `hz` is `None`, each tick stamps one capture on
    /// [`Robot::clock`], reads every camera and the state into it in
    /// parallel, within half a period, and sends it as [`Robot::send`] does.
    /// The ticks never drift, and a slow reader costs its own frames only:
    /// see [`run`](crate::run). The actions reach [`Robot::on_actions`].
    ///
    /// The run lasts until [`Robot::stop`], [`RunHandle::stop`] or
    /// [`Robot::disconnect`]. A send that fails, as one does while the
    /// session is not ready, is logged and counted in
    /// [`RunStats::send_errors`], and the run goes on.
    ///
    /// # Errors
    ///
    /// [`RunError::NotConnected`] before [`Robot::connect`] succeeds;
    /// [`RunError::AlreadyRunning`] while a run started before has not
    /// ended; [`RunError::NoRate`] with no `hz` for a model that states no
    /// rate, and [`RunError::InvalidRate`] for a rate not above zero;
    /// [`RunError::NoReaders`] with nothing to read;
    /// [`RunError::UnknownCamera`] for a camera reader of a camera the robot
    /// did not publish.
    pub fn start(self: &Arc<Self>, hz: Option<f64>) -> Result<RunHandle, RunError> {
        let mut running = self.run.lock().unwrap();
        if running.as_ref().is_some_and(|run| !run.stopped()) {
            return Err(RunError::AlreadyRunning);
        }
        let Some(published) = self
            .queues
            .lock()
            .unwrap()
            .as_ref()
            .map(FrameQueues::cameras)
        else {
            return Err(RunError::NotConnected);
        };
        let hz = hz.or_else(|| self.model_hz()).ok_or(RunError::NoRate)?;
        let registry = self.registry.lock().unwrap();
        let readers = registry.readers();
        if let Some(camera) = readers
            .cameras()
            .into_iter()
            .find(|c| !published.contains(c))
        {
            return Err(RunError::UnknownCamera { camera, published });
        }
        let robot = Arc::downgrade(self);
        let handle = run::start(readers, hz, self.clock, sink(robot))?;
        *running = Some(handle.clone());
        Ok(handle)
    }

    /// Runs the robot's loop as [`Robot::start`] does, and blocks until it
    /// ends, by [`Robot::stop`] from another thread or by
    /// [`Robot::disconnect`]; returns what it did.
    ///
    /// # Errors
    ///
    /// The errors of [`Robot::start`].
    pub fn run(self: &Arc<Self>, hz: Option<f64>) -> Result<RunStats, RunError> {
        Ok(self.start(hz)?.wait())
    }

    /// The run [`Robot::start`] started last, running or ended, to wait for
    /// and to read its [`RunStats`]; `None` before the robot ever ran.
    pub fn last_run(&self) -> Option<RunHandle> {
        self.run.lock().unwrap().clone()
    }

    /// Stops the run [`Robot::start`] started, if one runs, without waiting
    /// for it: no tick fires after the one in flight.
    pub fn stop(&self) {
        if let Some(run) = self.run.lock().unwrap().as_ref() {
            run.stop();
        }
    }

    /// How many captures sent with [`Robot::send`] still wait for their
    /// actions: those whose [`PendingActions`] is kept, not cancelled, and
    /// not answered yet.
    pub fn waiting_captures(&self) -> usize {
        self.actions.pending().waiting()
    }

    /// What each camera's send queue has done since the robot connected: the
    /// frames handed to the encoder and those dropped from a full queue. In
    /// the order of [`Robot::cameras`]; empty while disconnected.
    pub fn send_stats(&self) -> Vec<CameraSendStats> {
        self.queues
            .lock()
            .unwrap()
            .as_ref()
            .map(FrameQueues::stats)
            .unwrap_or_default()
    }

    /// Sets the callback that receives the policy's [`Actions`], replacing
    /// the one set before.
    ///
    /// The callback runs on one thread of the SDK, never the caller's, once
    /// for each `actions` message, in the order they arrived; one call ends
    /// before the next begins. It holds that thread while it runs, so actions
    /// that arrive meanwhile wait their turn: a callback that must do slow
    /// work hands it off. Actions that arrive while no callback is set are
    /// dropped. A malformed `actions` message, and `actions_failed` for a
    /// step whose policy failed, are logged and never reach the callback.
    /// Neither do actions computed in an episode other than the one running:
    /// once an episode ended, or another started, its chunks are dropped.
    ///
    /// The callback may be set before [`Robot::connect`], and stays set across
    /// connections.
    pub fn on_actions(&self, callback: impl Fn(Actions) + Send + Sync + 'static) {
        self.actions.set(Arc::new(callback));
    }

    /// Sets the callback that plays the policy's actions, one row at a time,
    /// each when it is due on [`Robot::clock`], replacing the one set before.
    ///
    /// Row `i` of a chunk is due at the chunk's `capture_time_us` plus
    /// `i * dt_ms`. A row whose time passed before it could play is skipped;
    /// a chunk of a later step replaces the rows not yet played of the one
    /// before; a chunk of a step that is not after the newest is ignored
    /// ([`execute`](crate::execute)). The callback runs on one thread of the
    /// SDK, never the caller's nor the one [`Robot::on_actions`] runs on, one
    /// row at a time, in order: it should hand the row to the robot and
    /// return, as one that takes longer than `dt_ms` makes the rows after it
    /// late. It plays the same chunks [`Robot::on_actions`] receives, and
    /// each before that callback runs.
    ///
    /// Once every row of a chunk was reached, the robot reports to the model
    /// how many of them played, with `executed {step, rows}`, unless
    /// [`RobotConfig::auto_executed`] is off. Rows skipped as late, dropped
    /// by a newer chunk, or whose callback panicked are not counted; a chunk
    /// replaced before its end is not reported ([`executed`](crate::executed)).
    /// A model whose role list does not offer `executed` gets no report.
    ///
    /// The callback may be set before [`Robot::connect`], and stays set across
    /// connections; what was queued is dropped at [`Robot::disconnect`].
    pub fn execute(&self, callback: impl Fn(ActionRow) + Send + Sync + 'static) {
        let mut slot = self.executor.lock().unwrap();
        let executor = slot.get_or_insert_with(|| {
            let executor = Arc::new(Executor::start(self.clock));
            if self.config.auto_executed {
                let (peer, joined) = (self.peer.clone(), Arc::clone(&self.joined));
                executor.on_done(Arc::new(move |report| {
                    let joined = joined.lock().unwrap().clone();
                    match send_executed(&peer, joined.as_ref(), report) {
                        Ok(()) => {}
                        Err(error @ ExecutedError::Core(_)) => log::warn!(
                            "did not report the {} rows played of step {}: {error}",
                            report.rows,
                            report.step
                        ),
                        Err(error) => log::debug!(
                            "did not report the rows played of step {}: {error}",
                            report.step
                        ),
                    }
                }));
            }
            let player = Arc::downgrade(&executor);
            self.actions.set_player(Arc::new(move |actions| {
                if let Some(executor) = player.upgrade() {
                    executor.offer(actions);
                }
            }));
            executor
        });
        executor.set(Arc::new(callback));
    }

    /// Reports to the model that the robot played `rows` rows of the newest
    /// chunk it received, with `executed {step, rows}`, and returns the
    /// report sent; for a robot that plays its chunks itself, from
    /// [`Robot::on_actions`].
    ///
    /// `rows` counts the rows played, from the chunk's first row on, not
    /// those received: one the robot skipped or never reached is left out.
    /// The report is for the newest chunk the robot received in this session,
    /// so it is sent once the robot is done with that chunk, before the next
    /// one arrives; a model whose policy waits for it (`trigger =
    /// "executed"`) sends no other until then. The model ignores a report
    /// for any other step than the newest it sent. Never waits for the model.
    ///
    /// # Errors
    ///
    /// [`ExecutedError::NotConnected`] before [`Robot::connect`] succeeds or
    /// after [`Robot::disconnect`]; [`ExecutedError::NoActions`] before any
    /// chunk reached the robot in this session; [`ExecutedError::NotAllowed`]
    /// when the robot's role may not send `executed`; either way nothing was
    /// sent. [`ExecutedError::Core`] when the data channel refused it.
    pub fn executed(&self, rows: usize) -> Result<ExecutedReport, ExecutedError> {
        let joined = self.joined().ok_or(ExecutedError::NotConnected)?;
        let step = self.actions.newest_step().ok_or(ExecutedError::NoActions)?;
        let report = ExecutedReport { step, rows };
        send_executed(&self.peer, Some(&joined), report)?;
        Ok(report)
    }

    /// What [`Robot::execute`] played so far, or `None` before it was set.
    pub fn playback_stats(&self) -> Option<PlaybackStats> {
        self.executor
            .lock()
            .unwrap()
            .as_ref()
            .map(|executor| executor.stats())
    }

    /// Sets the callback that hears of each time the robot holds, replacing
    /// the one set before.
    ///
    /// A hold starts when the robot is left without fresh actions: no chunk
    /// within [`RobotConfig::action_timeout_ms`] (`no_actions`), a step the
    /// policy failed (`actions_failed`), the session no longer ready
    /// (`disconnected`), the running episode's end (`episode_ended`), or an
    /// operator turning the policy off (`policy_disabled`). The callback is
    /// called once per hold, with the reason it started for; nothing else
    /// that happens while the robot holds calls it again. The hold ends at
    /// the next chunk the robot hands on, and the next reason after that
    /// starts a new one ([`hold`](crate::hold)).
    ///
    /// The callback runs on one thread of the SDK, never the caller's nor
    /// the one [`Robot::on_actions`] runs on, one call at a time, in the
    /// order the holds started; it should bring the robot to rest and
    /// return. Holds that start while no callback is set are not handed on.
    ///
    /// The callback may be set before [`Robot::connect`], and stays set across
    /// connections.
    pub fn on_hold(&self, callback: impl Fn(Hold) + Send + Sync + 'static) {
        self.holds.set(Arc::new(callback));
    }

    /// The hold the robot is in, as it started; `None` while it has fresh
    /// actions, or none were due yet.
    pub fn held(&self) -> Option<Hold> {
        self.holds.held()
    }

    /// Sets the callback that hears of each step of the robot's connection,
    /// replacing the one set before: connected, lost, trying again, back, or
    /// given up ([`ConnectionEvent`]).
    ///
    /// The callback runs on one thread of the SDK, never the caller's nor
    /// the one [`Robot::on_actions`] or [`Robot::on_hold`] runs on, one call
    /// at a time, in the order the steps happened. A lost connection also
    /// starts a hold with `disconnected`, heard by [`Robot::on_hold`], which
    /// is where the robot comes to rest; this callback is for following the
    /// connection. Steps that happen while no callback is set are not handed
    /// on.
    ///
    /// The callback may be set before [`Robot::connect`], and stays set across
    /// connections.
    pub fn on_connection(&self, callback: impl Fn(ConnectionEvent) + Send + Sync + 'static) {
        self.connection.set(Arc::new(callback));
    }

    /// The future that reconnects the robot once its session stops being
    /// ready while the robot is connected, for the host to spawn once on its
    /// async runtime, next to what feeds the robot its transport's events.
    ///
    /// Without it running, a robot that loses its session stays
    /// disconnected. With it, the robot reconnects as
    /// [`RobotConfig::reconnect`] says ([`reconnect`](crate::reconnect)):
    /// waiting longer after each attempt that fails, it resumes the same
    /// session, or starts a new one when the runtime no longer keeps it, and
    /// joins, sets its fields and publishes its cameras again, as
    /// [`Robot::connect`] does. It gives up, and disconnects, on a failure
    /// retrying would not fix or after `max_attempts`. [`Robot::disconnect`]
    /// stops a reconnect running.
    ///
    /// The future follows the robot from the moment it is called, so call it
    /// before [`Robot::connect`]. It ends once the robot is dropped; it holds
    /// the robot weakly, so it never keeps it alive.
    pub fn keep_connected(self: &Arc<Self>) -> impl Future<Output = ()> + Send + 'static {
        let mut events = self.reactor.subscribe();
        let robot = Arc::downgrade(self);
        async move {
            while let Some(event) = events.next().await {
                if !matches!(event, ReactorEvent::StatusChanged(status) if status != ReactorStatus::Ready)
                {
                    continue;
                }
                let Some(robot) = robot.upgrade() else {
                    return;
                };
                robot.recover(&mut events).await;
            }
        }
    }

    /// The future that runs a stepped robot's steps, for the host to spawn
    /// once on its async runtime, next to [`Robot::keep_connected`]; in
    /// [`Mode::Streamed`] it has nothing to do, and ends at once.
    ///
    /// It takes the capture [`Robot::send`] left in the step slot, sends it
    /// as a step request, waits for the step's result, then takes the next,
    /// one step at a time ([`stepped`](crate::stepped)). The actions in each
    /// step's result reach [`Robot::on_actions`], [`Robot::execute`] and the
    /// capture's [`PendingActions`] as a streamed session's do; a policy that
    /// failed on the step starts a hold. A step that fails,
    /// refused by the model or lost with the connection, is logged, and the
    /// next capture steps all the same. Without it running, no step runs.
    ///
    /// The future ends once the robot is dropped; it holds the robot's core
    /// client, not the robot.
    pub fn keep_stepping(&self) -> impl Future<Output = ()> + Send + 'static {
        let stepped = self.config.mode == Mode::Stepped;
        let driver = self.stepper.driver();
        let reactor = Arc::clone(&self.reactor);
        let actions = self.actions.step_actions();
        async move {
            if !stepped {
                return;
            }
            driver.drive(&reactor, deliver_step_actions(actions)).await;
        }
    }

    /// What the steps of a stepped robot have done since it was created: the
    /// captures sent, those replaced in the slot, and the steps started,
    /// completed and failed. All zero in [`Mode::Streamed`].
    pub fn step_stats(&self) -> StepStats {
        self.stepper.stats()
    }

    /// Reconnects while the robot wants its connection and its session is
    /// not ready; returns once it is back, gave up, or was disconnected.
    async fn recover(&self, events: &mut UnboundedReceiver<ReactorEvent>) {
        while self.reactor.status() != ReactorStatus::Ready {
            let Some(cancel) = self.link.begin() else {
                return;
            };
            self.reconnect_until_ready(&cancel).await;
            self.link.end();
            // The reconnect's own status changes are spent; a loss after it
            // shows in the status, read again above.
            while events.try_recv().is_ok() {}
        }
    }

    /// Drops what the lost connection held, then reconnects with a backoff
    /// until the robot is back, gives up, or `cancel`.
    async fn reconnect_until_ready(&self, cancel: &CancelToken) {
        let Some(config) = self.config.reconnect else {
            self.connection.emit(
                ConnectionEvent::new(ConnectionState::Disconnected, 0)
                    .session(self.session_id())
                    .detail("the session stopped being ready; reconnecting is off"),
            );
            self.give_up().await;
            return;
        };
        self.connection.emit(
            ConnectionEvent::new(ConnectionState::Disconnected, 0)
                .session(self.session_id())
                .detail("the session stopped being ready"),
        );
        self.drop_connection();
        let mut attempt = 0_u32;
        let mut last_error = None;
        loop {
            attempt = attempt.saturating_add(1);
            if !config.allows(attempt) {
                let detail = match last_error {
                    Some(error) => format!("gave up after {} attempts: {error}", attempt - 1),
                    None => format!("gave up after {} attempts", attempt - 1),
                };
                self.fail(attempt - 1, detail).await;
                return;
            }
            let delay = last_error
                .as_ref()
                .and_then(RobotError::retry_after)
                .unwrap_or_else(|| config.delay(attempt));
            let mut event = ConnectionEvent::new(ConnectionState::Reconnecting, attempt)
                .session(self.session_id())
                .detail(format!("in {} ms", delay.as_millis()));
            if let Some(error) = &last_error {
                event = event.detail(format!(
                    "in {} ms; the attempt before failed: {error}",
                    delay.as_millis()
                ));
            }
            self.connection.emit(event);
            let wait = self.platform.sleep(delay);
            if let Either::Right(_) = select(wait, cancel.cancelled()).await {
                return;
            }
            let attempt_future = Box::pin(self.reconnect_once());
            match select(attempt_future, cancel.cancelled()).await {
                Either::Left((Ok(()), _)) => {
                    log::info!("the robot reconnected after {attempt} attempts");
                    self.connection.emit(
                        ConnectionEvent::new(ConnectionState::Reconnected, attempt)
                            .session(self.session_id()),
                    );
                    return;
                }
                Either::Left((Err(error), _)) if !error.recoverable() => {
                    self.fail(attempt, format!("gave up: {error}")).await;
                    return;
                }
                Either::Left((Err(error), _)) => {
                    log::warn!("could not reconnect the robot ({error}); trying again");
                    last_error = Some(error);
                }
                Either::Right(((), attempt_future)) => {
                    // Disconnected meanwhile: nothing the attempt started stays.
                    drop(attempt_future);
                    self.drop_connection();
                    let _ = self.reactor.disconnect(false).await;
                    return;
                }
            }
        }
    }

    /// One reconnect attempt: resumes the session when the runtime still
    /// keeps it, or starts a new one, then joins, sets the fields and
    /// publishes the cameras. A failed attempt leaves the transport down.
    async fn reconnect_once(&self) -> Result<(), RobotError> {
        let resumed = match self.reactor.session_id() {
            Some(_) => self.reactor.reconnect(None).await,
            None => Err(CoreError::InvalidState("no session to resume".into())),
        };
        match resumed {
            Ok(()) => {}
            Err(error) if error.recoverable() => return Err(error.into()),
            Err(error) => {
                // The session is gone: a new one, as a connect starts it.
                log::info!("the robot's session cannot be resumed ({error}); starting a new one");
                let _ = self.reactor.disconnect(false).await;
                return self.connect_once().await;
            }
        }
        match self.join_and_publish().await {
            Ok((joined, cameras)) => {
                self.connected_with(joined, cameras).await;
                Ok(())
            }
            Err(error) => {
                self.joined.lock().unwrap().take();
                // Keeps the session, for the next attempt to resume.
                let _ = self.reactor.disconnect(true).await;
                Err(error)
            }
        }
    }

    /// Drops what a lost connection held: the frames queued for its
    /// encoders, so the first frame of the next connection is a keyframe of a
    /// fresh capture; its role; its clock offset; the captures waiting for
    /// their actions; the capture waiting for a step; and the rows not
    /// played yet.
    fn drop_connection(&self) {
        self.queues.lock().unwrap().take();
        self.stepper.clear();
        self.joined.lock().unwrap().take();
        self.clock_offset.lock().unwrap().take();
        self.actions.pending().disconnect();
        if let Some(executor) = self.executor.lock().unwrap().as_ref() {
            executor.clear();
        }
    }

    /// Gives up reconnecting after `attempt` attempts, for `detail`: the
    /// robot is disconnected, and may connect anew.
    async fn fail(&self, attempt: u32, detail: String) {
        log::warn!("the robot stopped reconnecting: {detail}");
        self.connection.emit(
            ConnectionEvent::new(ConnectionState::Failed, attempt)
                .session(self.session_id())
                .detail(detail),
        );
        self.give_up().await;
    }

    /// Disconnects the robot, which no longer wants its connection.
    async fn give_up(&self) {
        self.link.release();
        self.stop();
        self.drop_connection();
        let _ = self.reactor.disconnect(false).await;
    }

    /// Sets the callback that receives the model's [`RobotStatus`],
    /// replacing the one set before.
    ///
    /// The model sends one right after the robot joins, whenever the
    /// session's state changes, about once a second while its policy runs,
    /// and in reply to each `get_robot_status`, including those
    /// [`Robot::measure_clock_offset`] sends. The callback runs on one thread
    /// of the SDK, never the caller's nor the one [`Robot::on_actions`] runs
    /// on, once for each status, in the order they arrived, one call at a
    /// time. Statuses that arrive while no callback is set are dropped; a
    /// malformed one is logged and never reaches the callback.
    ///
    /// The callback may be set before [`Robot::connect`], and stays set across
    /// connections.
    pub fn on_status(&self, callback: impl Fn(RobotStatus) + Send + Sync + 'static) {
        self.status.set(Arc::new(callback));
    }

    /// The offset between this robot's clock and the runtime's, as last
    /// measured and reported to the model. `None` until one is, and after
    /// [`Robot::disconnect`].
    pub fn clock_offset(&self) -> Option<ClockOffset> {
        *self.clock_offset.lock().unwrap()
    }

    /// Measures the offset between this robot's clock and the runtime's over
    /// [`OFFSET_ROUNDS`] round trips of `get_robot_status`, one after the
    /// other, and reports it to the model with `clock_offset`.
    ///
    /// [`Robot::connect`] does this once; a robot that runs for long calls it
    /// again now and then, as the two clocks drift apart. The offset serves
    /// the model's latency figures only: no stamp is ever corrected by it.
    ///
    /// # Errors
    ///
    /// [`ClockOffsetError::Command`] before [`Robot::connect`] succeeds, when
    /// the robot's role may not send `get_robot_status` or `clock_offset`, or
    /// the model refused one; [`ClockOffsetError::NoStatus`] and
    /// [`ClockOffsetError::Status`] when its reply was not a `robot_status`
    /// this SDK can read. Either way the offset held before is kept.
    pub async fn measure_clock_offset(&self) -> Result<ClockOffset, ClockOffsetError> {
        let joined = self.joined();
        let offset =
            clock_offset::measure(&self.reactor, &self.clock, joined.clone(), OFFSET_ROUNDS)
                .await?;
        clock_offset::report(&self.reactor, joined, &offset).await?;
        *self.clock_offset.lock().unwrap() = Some(offset);
        Ok(offset)
    }

    /// The session this robot is connected to, if any.
    pub fn session_id(&self) -> Option<String> {
        self.reactor.session_id()
    }

    /// The model's answer to this robot's `join`: its role, and the commands
    /// it may send. `None` until [`Robot::connect`] succeeds, and after
    /// [`Robot::disconnect`].
    pub fn joined(&self) -> Option<Joined> {
        self.joined.lock().unwrap().clone()
    }

    /// The commands this robot may send with [`Robot::send_command`], as the
    /// model's `joined` lists them. Empty while disconnected.
    pub fn commands(&self) -> Vec<String> {
        self.joined().map(|j| j.commands).unwrap_or_default()
    }

    /// Sends the command `command` with `data` to the model, and returns its
    /// reply, if it sent one.
    ///
    /// Only the commands [`Robot::commands`] lists are sent, and never `join`
    /// again: the robot keeps its role for the whole connection.
    ///
    /// # Errors
    ///
    /// [`CommandError::NotConnected`] before [`Robot::connect`] succeeds or
    /// after [`Robot::disconnect`]; [`CommandError::NotAllowed`] for a command
    /// the robot's role may not send, and nothing was sent;
    /// [`CommandError::Core`] when the request failed or the model refused
    /// the command.
    pub async fn send_command(
        &self,
        command: &str,
        data: Value,
    ) -> Result<Option<Value>, CommandError> {
        send_allowed(&self.reactor, self.joined(), command, data).await
    }

    /// Starts an episode with `start`'s task, seed and metadata, and returns
    /// it as the model announced it.
    ///
    /// From now on until it ends, only chunks computed in it reach
    /// [`Robot::on_actions`]: one of an episode before it, still on its way,
    /// is dropped.
    ///
    /// # Errors
    ///
    /// [`EpisodeError::Command`] before [`Robot::connect`] succeeds, when the
    /// robot's role may not send `start_episode`, or when the model refused
    /// it: while an episode already runs (`episode_running`), or for a field
    /// it cannot take (`invalid_episode`). [`EpisodeError::NotAnnounced`] and
    /// [`EpisodeError::Malformed`] when the model accepted it but did not
    /// announce the episode in a way this SDK can read.
    pub async fn start_episode(&self, start: &EpisodeStart) -> Result<Episode, EpisodeError> {
        let tracker = self.actions.episodes();
        episode::start(&self.reactor, self.joined(), tracker, start).await
    }

    /// Ends episode `id`, as `aborted` when the attempt was given up, and
    /// returns how the model announced its end.
    ///
    /// Returns `Ok(None)`, and sends nothing, when episode `id` no longer
    /// runs: it already ended by the model's step limit, by another client
    /// or by a reset. So a robot that ends its episode never ends another a
    /// client started since. Once it returns, no chunk of episode `id`
    /// reaches [`Robot::on_actions`].
    ///
    /// # Errors
    ///
    /// [`EpisodeError::Command`] when the command was not sent, or the model
    /// refused it for another reason than no episode running.
    /// [`EpisodeError::NotAnnounced`] and [`EpisodeError::Malformed`] as
    /// [`Robot::start_episode`].
    pub async fn end_episode(
        &self,
        id: u64,
        aborted: bool,
    ) -> Result<Option<EpisodeEnded>, EpisodeError> {
        let tracker = self.actions.episodes();
        episode::end(&self.reactor, self.joined(), tracker, id, aborted).await
    }

    /// Runs episode `id` until it ends, and returns how it turned out.
    ///
    /// It ends by the model (its step limit, a reset), by another client, or
    /// by the robot: once [`Robot::on_actions`] returned from its
    /// `max_steps`-th chunk of the episode, the robot ends it with
    /// `end_episode`, not as aborted. With `max_steps` `None`, only the model
    /// or another client ends it. An episode that already ended, if it is the
    /// newest that did, returns at once.
    ///
    /// The robot keeps doing what it does meanwhile: captures sent from
    /// elsewhere are what make the policy step.
    ///
    /// # Errors
    ///
    /// [`EpisodeError::NotRunning`] when episode `id` is neither running nor
    /// the newest that ended. [`EpisodeError::Disconnected`] when the robot
    /// is not connected, or loses its session before the episode ends. The
    /// errors of [`Robot::end_episode`] when ending it at `max_steps` fails.
    pub async fn run_episode(
        &self,
        id: u64,
        max_steps: Option<u64>,
    ) -> Result<EpisodeResult, EpisodeError> {
        let tracker = self.actions.episodes();
        episode::run(&self.reactor, self.joined(), tracker, id, max_steps).await
    }

    /// Runs `count` episodes in a row, each started with `start`, and
    /// returns how each turned out, in order: for an evaluation.
    ///
    /// Before each, `before_each` is called with its index, from 0, to set
    /// the scene; it runs on the caller's task, so the episode starts once it
    /// returns. Each episode then runs as [`Robot::run_episode`] runs it, for
    /// at most `max_steps` steps.
    ///
    /// # Errors
    ///
    /// The first error of [`Robot::start_episode`] or
    /// [`Robot::run_episode`]; the episodes after it are not run.
    pub async fn run_episodes(
        &self,
        start: &EpisodeStart,
        count: usize,
        mut before_each: impl FnMut(usize),
        max_steps: Option<u64>,
    ) -> Result<Vec<EpisodeResult>, EpisodeError> {
        let mut results = Vec::with_capacity(count);
        for index in 0..count {
            before_each(index);
            let episode = self.start_episode(start).await?;
            results.push(self.run_episode(episode.id, max_steps).await?);
        }
        Ok(results)
    }

    /// The episode running, as the robot last heard from the model; `None`
    /// before one starts, once it ended, and for a model without episodes.
    pub fn running_episode(&self) -> Option<u64> {
        self.actions.episodes().running()
    }

    /// The step results of the newest session this robot connected to,
    /// which outlive it by [`STEP_RESULTS_RETENTION`]; `None` before it ever
    /// connected.
    ///
    /// [`STEP_RESULTS_RETENTION`]: crate::results::STEP_RESULTS_RETENTION
    pub fn step_results(&self) -> Option<StepResults> {
        let session = self.last_session.lock().unwrap();
        let (session_id, _) = session.as_ref()?;
        Some(StepResults::new(
            Arc::clone(&self.http),
            Arc::clone(&self.auth),
            Arc::clone(&self.platform),
            &self.config.api_url,
            session_id,
        ))
    }

    /// The steps of episode `id` the model still keeps, in order, each with
    /// its `step.json` and the files it kept: see
    /// [`StepResults::episode_steps`]. Works once the robot disconnected, for
    /// its newest session, until the results age out.
    ///
    /// # Errors
    ///
    /// [`ResultsError::NoSession`] before the robot ever connected; the
    /// errors of [`StepResults::episode_steps`] otherwise.
    pub async fn episode_steps(&self, id: u64) -> Result<Vec<EpisodeStep>, ResultsError> {
        let results = self.step_results().ok_or(ResultsError::NoSession)?;
        results.episode_steps(id).await
    }

    /// Copies every file the steps of episode `id` kept into `dir`, with the
    /// episode as it ended, when the robot heard it end, and the cameras the
    /// robot published: see [`StepResults::record_episode`]. The directory
    /// outlives the step results, and `reactor-robot export` turns it into a
    /// dataset.
    ///
    /// # Errors
    ///
    /// [`ResultsError::NoSession`] before the robot ever connected; the
    /// errors of [`StepResults::record_episode`] otherwise.
    pub async fn record_episode(
        &self,
        id: u64,
        dir: &Path,
    ) -> Result<EpisodeRecording, ResultsError> {
        let results = self.step_results().ok_or(ResultsError::NoSession)?;
        let cameras = self
            .last_session
            .lock()
            .unwrap()
            .as_ref()
            .map(|(_, cameras)| cameras.clone())
            .unwrap_or_default();
        let ended = self.actions.episodes().ended(id);
        results
            .record_episode(id, dir, &cameras, ended.as_ref())
            .await
    }

    /// Starts a session of the model, waits until it is ready, joins it as
    /// [`ROBOT_ROLE`], and publishes the cameras; returns a [`RobotFuture`]
    /// to await, or to block on with [`RobotFuture::result`].
    ///
    /// The future holds the robot on its own, so it may move to another
    /// thread or be spawned. Like any Rust future it does nothing until it is
    /// driven.
    ///
    /// An attempt that fails for a reason of the moment
    /// ([`RobotError::recoverable`]: the network, a session not ready in
    /// time, a server error, a transport that dropped) is tried again, after
    /// the wait the server asked for or else on [`CONNECT_RETRY`], until the
    /// session is ready. So the connect only ends with a robot connected, an
    /// error retrying would not fix, or a cancel: bound it with the timeout
    /// of [`RobotFuture::result`], or with the caller's own, and cancel it
    /// then. Cancelling stops the attempt where it stands and disconnects
    /// what it started.
    ///
    /// The offer carries every input of the model `sendonly` and every output
    /// `recvonly`, and no output is resumed, so no media reaches the robot.
    /// Once the robot has joined, the cameras with a reader
    /// ([`Robot::camera`]) are checked against the model, the fields set with
    /// [`Robot::set`] are sent, and the cameras are published: those in
    /// [`RobotConfig::cameras`], or every video input of the model when that
    /// is empty.
    ///
    /// Then, when the robot's role may send both `get_robot_status` and
    /// `clock_offset`, it measures and reports its clock offset, as
    /// [`Robot::measure_clock_offset`] does. That serves the model's metrics
    /// only, so a failure is logged and the robot stays connected.
    ///
    /// # Errors
    ///
    /// [`RobotError::Core`] when the session, the transport or a publish
    /// fails for good, including when the runtime started the session in
    /// another mode than [`RobotConfig::mode`], or when the robot is already
    /// connected. [`RobotError::Join`] when the model refused the robot's
    /// role or answered it with something this SDK cannot read, as a model
    /// that is no robot policy does. [`RobotError::UnknownCamera`] when a
    /// camera asked for, or one with a reader, is not a video input of the
    /// model; [`RobotError::CameraNotPublished`] when one with a reader is,
    /// but the robot does not publish it. [`RobotError::Set`] when a field
    /// set could not be. [`RobotError::Future`] when the connect was
    /// cancelled. Either way the robot is disconnected again.
    pub fn connect(self: &Arc<Self>) -> RobotFuture<(), RobotError> {
        let robot = Arc::clone(self);
        RobotFuture::new(move |cancel| async move { robot.connect_until_ready(cancel).await })
    }

    /// Connects, trying again after each failure of the moment, until the
    /// robot is connected, a failure retrying would not fix, or `cancel`.
    async fn connect_until_ready(&self, cancel: CancelToken) -> Result<(), RobotError> {
        let mut backoff = CONNECT_RETRY.backoff();
        loop {
            let attempt = Box::pin(self.connect_once());
            let error = match select(attempt, cancel.cancelled()).await {
                Either::Left((Ok(()), _)) => {
                    self.link.connected();
                    self.connection.emit(
                        ConnectionEvent::new(ConnectionState::Connected, 0)
                            .session(self.session_id()),
                    );
                    return Ok(());
                }
                Either::Left((Err(error), _)) => error,
                Either::Right(((), attempt)) => {
                    drop(attempt);
                    self.disconnect().await;
                    return Err(FutureError::Cancelled.into());
                }
            };
            if !error.recoverable() {
                return Err(error);
            }
            let delay = error.retry_after().unwrap_or_else(|| backoff.next_delay());
            log::warn!("could not connect the robot ({error}); trying again in {delay:?}");
            let wait = self.platform.sleep(delay);
            if let Either::Right(_) = select(wait, cancel.cancelled()).await {
                return Err(FutureError::Cancelled.into());
            }
        }
    }

    /// One attempt at connecting; a failed one leaves the robot disconnected.
    async fn connect_once(&self) -> Result<(), RobotError> {
        // Episodes and steps are numbered per session: a new one starts
        // unheard of.
        self.actions.episodes().reset();
        self.actions.forget_steps();
        self.holds.connected();
        self.reactor
            .connect(ConnectOptions {
                auto_resume_tracks: Some(false),
                ..Default::default()
            })
            .await?;
        match self.join_and_publish().await {
            Ok((joined, cameras)) => {
                self.connected_with(joined, cameras).await;
                Ok(())
            }
            Err(error) => {
                self.joined.lock().unwrap().take();
                let _ = self.reactor.disconnect(false).await;
                Err(error)
            }
        }
    }

    /// What a connection that joined as `joined` and published `cameras`
    /// starts with: the cameras' send queues, the session its step results
    /// are read from, and the clock offset, when the role may measure it.
    async fn connected_with(&self, joined: Joined, cameras: Vec<String>) {
        if let Some(session_id) = self.reactor.results_session_id() {
            *self.last_session.lock().unwrap() = Some((session_id, cameras.clone()));
        }
        let sink = Arc::clone(&self.reactor) as Arc<dyn FrameSink>;
        *self.queues.lock().unwrap() = Some(FrameQueues::start(&cameras, sink));
        let measures = joined.allows(GET_ROBOT_STATUS) && joined.allows(CLOCK_OFFSET);
        if measures {
            if let Err(error) = self.measure_clock_offset().await {
                log::warn!("did not report the clock offset to the model: {error}");
            }
        }
    }

    /// Ends the session this robot created, or leaves the one it joined.
    ///
    /// Every capture still waiting for its actions ends with
    /// [`PendingError::Disconnected`](crate::pending::PendingError::Disconnected).
    /// A reconnect running stops, and the robot is not reconnected.
    pub async fn disconnect(&self) {
        self.link.release();
        self.stop();
        self.queues.lock().unwrap().take();
        self.stepper.clear();
        self.actions.pending().disconnect();
        self.joined.lock().unwrap().take();
        self.clock_offset.lock().unwrap().take();
        if let Some(executor) = self.executor.lock().unwrap().as_ref() {
            executor.clear();
        }
        let _ = self.reactor.disconnect(false).await;
    }

    /// Joins, checks the cameras with a reader, sends the fields set, and
    /// publishes the cameras.
    ///
    /// The robot's `joined` is kept as soon as the model answers, so a field
    /// set meanwhile is sent by [`Robot::set`] itself if this already read
    /// the fields: none is left out.
    async fn join_and_publish(&self) -> Result<(Joined, Vec<String>), RobotError> {
        let joined = join(&self.reactor, ROBOT_ROLE).await?;
        *self.joined.lock().unwrap() = Some(joined.clone());
        self.stepper.set_history(joined.history, joined.period_us);
        let tracks = self.reactor.tracks();
        let cameras = select_cameras(&tracks, &self.config.cameras)?;
        let checked = self
            .registry
            .lock()
            .unwrap()
            .check_cameras(&video_inputs(&tracks), &cameras);
        checked.map_err(|mismatch| match mismatch {
            CameraMismatch::Unknown { camera, available } => {
                RobotError::UnknownCamera { camera, available }
            }
            CameraMismatch::NotPublished { camera, published } => {
                RobotError::CameraNotPublished { camera, published }
            }
        })?;
        let fields = self.fields();
        self.send_fields(joined.clone(), fields).await?;
        for camera in &cameras {
            self.reactor.publish_track(camera).await?;
        }
        Ok((joined, cameras))
    }
}

/// Where a run of the robot sends each tick's capture: to the robot, while
/// it is alive. A failed send is logged once, until a send succeeds again.
fn sink(robot: Weak<Robot>) -> impl FnMut(Capture) -> ControlFlow<(), bool> + Send + 'static {
    let mut failing = false;
    move |capture| {
        let Some(robot) = robot.upgrade() else {
            return ControlFlow::Break(());
        };
        match robot.send(capture) {
            Ok(_) => {
                failing = false;
                ControlFlow::Continue(true)
            }
            Err(error) => {
                if !failing {
                    log::warn!("the robot's run could not send a capture: {error}");
                }
                failing = true;
                ControlFlow::Continue(false)
            }
        }
    }
}

/// The video inputs of `tracks`, the model's cameras, in the order `tracks`
/// declares them.
fn video_inputs(tracks: &[TrackCapability]) -> Vec<String> {
    tracks
        .iter()
        .filter(|t| t.kind == TrackKind::Video && t.direction == TrackDirection::Sendonly)
        .map(|t| t.name.clone())
        .collect()
}

/// The cameras to publish: those `wanted`, or every video input of `tracks`
/// when `wanted` is empty, in the order `tracks` declares them.
fn select_cameras(
    tracks: &[TrackCapability],
    wanted: &[String],
) -> Result<Vec<String>, RobotError> {
    let available = video_inputs(tracks);
    if let Some(camera) = wanted.iter().find(|c| !available.contains(c)) {
        return Err(RobotError::UnknownCamera {
            camera: camera.clone(),
            available,
        });
    }
    if wanted.is_empty() {
        return Ok(available);
    }
    Ok(available
        .into_iter()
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

    fn contract() -> Vec<TrackCapability> {
        vec![
            track("main_video", TrackKind::Video, TrackDirection::Recvonly),
            track("wrist", TrackKind::Video, TrackDirection::Sendonly),
            track("mic", TrackKind::Audio, TrackDirection::Sendonly),
            track("scene", TrackKind::Video, TrackDirection::Sendonly),
        ]
    }

    #[test]
    fn every_video_input_is_a_camera_by_default() {
        assert_eq!(
            select_cameras(&contract(), &[]).unwrap(),
            ["wrist", "scene"]
        );
    }

    #[test]
    fn only_the_cameras_asked_for_in_contract_order() {
        let wanted = ["scene".to_string(), "wrist".to_string()];
        assert_eq!(
            select_cameras(&contract(), &wanted).unwrap(),
            ["wrist", "scene"]
        );
        assert_eq!(
            select_cameras(&contract(), &wanted[..1]).unwrap(),
            ["scene"]
        );
    }

    #[test]
    fn an_output_an_audio_input_or_an_unknown_name_is_no_camera() {
        for name in ["main_video", "mic", "elbow"] {
            match select_cameras(&contract(), &[name.to_string()]) {
                Err(RobotError::UnknownCamera { camera, available }) => {
                    assert_eq!(camera, name);
                    assert_eq!(available, ["wrist", "scene"]);
                }
                other => panic!("{name}: expected UnknownCamera, got {other:?}"),
            }
        }
    }
}
