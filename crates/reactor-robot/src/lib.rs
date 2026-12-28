//! Robot SDK of the Reactor client, built on [`reactor_core`]. Experimental.
//!
//! Experimental: this crate, and the wire messages of the policy models it
//! talks to (reactor-runtime's `ReactorRobotApp`), may change in a minor
//! release.
//!
//! A robot sends what it observes — camera frames and its state — to a policy
//! model, and receives actions back. Every observation carries one stamp,
//! `capture_time_us`, read from the robot's [`Clock`] when the observation was
//! captured; the model pairs frames and state by that stamp, and every action
//! it returns names the stamp of the observation it came from.
//!
//! A [`Robot`] connects to the model with a [`RobotConfig`], publishes the
//! model's camera inputs, and receives none of its outputs. [`Robot::send`]
//! sends a [`Capture`]: its frames to the camera encoders and its state on the
//! data channel, all under the capture's stamp. The model answers each step
//! with [`Actions`] that name the stamp they came from, handed to the callback
//! set with [`Robot::on_actions`].
//!
//! An [`Operator`] joins the session a robot started, by its id, and watches
//! what the model shows with [`Operator::watch`]: a camera by its name, which
//! resumes the camera's view, or any other output. Everything it does not
//! watch stays paused. The frames of what it watches reach the callback set
//! with [`Operator::on_frame`], each frame of a view with the stamp of the
//! capture it shows. The model's actions reach the callback set with
//! [`Operator::on_actions`] as [`JoinedActions`]: each joined to the frames of
//! the capture its step observed, and naming the cameras whose frame is
//! missing.
//!
//! Each client takes its role in the session as it connects: a robot joins
//! as `robot`, an operator as `operator`. The model answers with the commands
//! that role may send, and the client sends no other
//! ([`join_role`](crate::join_role)).
//!
//! Both follow how the session goes with `robot_status`, typed as
//! [`RobotStatus`] and handed to the callback set with [`Robot::on_status`]
//! or [`Operator::on_status`]. Once connected, a robot measures the offset
//! between its clock and the runtime's, and reports it, so the model can tell
//! how long a capture took to become actions
//! ([`clock_offset`](crate::clock_offset)).
//!
//! Every call that goes over the network returns a [`RobotFuture`]: awaited
//! from async code, or blocked on with [`RobotFuture::result`] and a timeout,
//! and cancelled with [`RobotFuture::cancel`]. [`Robot::connect`] is one,
//! and tries again until the session is ready ([`future`](crate::future)).
//! So is what [`Robot::send`] returns, [`PendingActions`]: the first actions
//! the policy computes from that capture ([`pending`](crate::pending)).
//!
//! A robot that does not run its own loop has the SDK run it with
//! [`Robot::start`] or [`Robot::run`]: a tick at a fixed rate that never
//! drifts, one capture under one stamp per tick, and the cameras and the
//! state read in parallel, each within half a period ([`run`](crate::run)).
//! What it reads is registered with [`Robot::camera`] and [`Robot::state`],
//! and the model's fields to set with [`Robot::set`]: both are checked
//! against the model as the robot connects, and the fields sent at every
//! connect ([`registry`](crate::registry)). A camera whose driver delivers
//! frames on its own callback is read through a push source: the driver
//! pushes each frame with its stamp, and each capture takes the newest, once,
//! while it is fresh; a Linux camera can be read and converted to RGB8 by the
//! SDK itself, through V4L2 ([`sources`](crate::sources)).
//!
//! A robot whose model steps on request, in [`Mode::Stepped`], sends each
//! capture as one step request: its frames and its state under its stamp,
//! with at most one step in flight and the newest capture waiting for it in
//! a slot of one, replacing an older one there. For a model whose
//! observation holds a history, each request also carries the frames of the
//! captures since the last one nearest the instants of that window, in stamp
//! order ([`stepped`](crate::stepped)).
//!
//! A robot that plays the chunks as they come has the SDK play them with
//! [`Robot::execute`]: each row handed on when it is due on the robot's
//! clock, `dt_ms` apart from the capture it answers, late rows skipped, and
//! a newer chunk replacing the rows of the one before
//! ([`execute`](crate::execute)). Each chunk it played is reported to the
//! model with the rows that played, so a policy can wait for the robot to
//! be done before it steps again; a robot that plays its chunks itself
//! reports with [`Robot::executed`] ([`executed`](crate::executed)).
//!
//! A robot left without fresh actions holds until the next chunk, and hears
//! why with [`Robot::on_hold`], once per hold: no chunk within
//! [`RobotConfig::action_timeout_ms`], a step the policy failed, the session
//! lost, the episode ended, or the policy turned off ([`hold`](crate::hold)).
//! A robot that loses its session reconnects with a backoff, joins again,
//! sets its fields again and publishes its cameras again, and hears each step
//! with [`Robot::on_connection`] ([`reconnect`](crate::reconnect)).
//!
//! A robot runs its attempts at a task as episodes, started with
//! [`Robot::start_episode`] and ended with [`Robot::end_episode`], or, saying
//! how they turned out, with [`Robot::end_episode_with`]. Every
//! chunk names the episode it was computed in, and a robot never hands on a
//! chunk of an episode other than the one running ([`episode`](crate::episode)).
//! An operator hears each boundary with [`Operator::on_episode`], and may
//! start an episode or end the one running, with how it turned out.
//!
//! A model that saves step results keeps what each step of an episode did
//! for 300 s: a robot reads them with [`Robot::episode_steps`], and copies
//! them to a directory with [`Robot::record_episode`], which
//! `reactor-robot export` turns into a LeRobot dataset or an MCAP file
//! ([`results`](crate::results), and `export` with the feature of that
//! name).
//!
//! A recorded robot can be played back to a model at its original rate and
//! stamps, with faults injected on the way, to see what the model makes of a
//! late camera, lost frames, stamps that go back or a link that drops
//! ([`replay`](crate::replay)).

pub mod actions;
pub mod capture;
pub mod clock;
pub mod clock_offset;
pub mod config;
pub mod episode;
pub mod execute;
pub mod executed;
#[cfg(feature = "export")]
pub mod export;
pub mod future;
mod halt;
pub mod hold;
pub mod join;
pub mod join_role;
pub mod operator;
pub mod pending;
pub mod reconnect;
pub mod registry;
pub mod replay;
pub mod results;
pub mod robot;
pub mod run;
pub mod send;
pub mod sources;
pub mod status;
pub mod stepped;

pub use actions::{Actions, ActionsError, ActionsFailed, Chunk, PolicyMessage, StepActions};
pub use capture::{Capture, CaptureError, CapturedFrame, Image, PixelFormat};
pub use clock::{
    Clock, DriftMonitor, DriftWarning, DEFAULT_DRIFT_SUSTAIN_US, DEFAULT_SYNC_TOLERANCE_US,
};
pub use clock_offset::{
    ClockOffset, ClockOffsetError, ClockOffsetEstimator, OffsetSample, OFFSET_ROUNDS, OFFSET_WINDOW,
};
pub use config::{Mode, RobotConfig};
pub use episode::{
    Episode, EpisodeEnd, EpisodeEnded, EpisodeError, EpisodeMessage, EpisodeResult, EpisodeStart,
    EpisodeState, EpisodeSummary, EpisodeTracker, RunEpisodesError, RunEpisodesStopped, Spawner,
    EPISODE_ANNOUNCE_TIMEOUT,
};
pub use execute::{
    due_us, ActionRow, DoneCallback, Executor, Next, Offer, OvertakenCheck, Playback,
    PlaybackStats, RowCallback, RowOutcome,
};
pub use executed::{ExecutedError, ExecutedReport, EXECUTED};
pub use future::{CancelToken, Cancelled, FutureError, RobotFuture};
pub use hold::{Hold, HoldCallback, HoldMonitor, HoldReason, Holds, DEFAULT_ACTION_TIMEOUT_MS};
pub use join::{FrameRing, JoinedActions, DEFAULT_FRAME_WINDOW_US, MAX_RING_FRAMES};
pub use join_role::{CommandError, JoinError, Joined, OPERATOR_ROLE, ROBOT_ROLE};
pub use operator::{
    view_of, EpisodeCallback, EpisodesWaker, FrameCallback, JoinedActionsCallback, Operator,
    OperatorConfig, OperatorEpisode, OperatorEpisodes, OperatorError, Pulled, ViewFrame,
    ACTIONS_DELIVERY_QUEUE, FRAME_DELIVERY_BYTES, FRAME_DELIVERY_QUEUE, VIEW_SUFFIX,
};
pub use pending::{PendingActions, PendingError};
pub use reconnect::{
    ConnectionCallback, ConnectionDelivery, ConnectionEvent, ConnectionState, Link, Reconnect,
    ReconnectConfig, DEFAULT_RECONNECT,
};
pub use registry::{CameraMismatch, Registry, SetError};
pub use results::{
    EpisodeRecord, EpisodeRecording, EpisodeStep, ResultsError, StepFileInfo, StepRecord,
    StepResults, STEP_RESULTS_RETENTION,
};
pub use robot::{Robot, RobotError, SendObservationError, CONNECT_RETRY};
pub use run::{CameraFrame, ReaderId, ReaderStats, Readers, RunError, RunHandle, RunStats};
pub use send::{CameraSendStats, SendError, StateLayout, FRAME_QUEUE_DEPTH};
pub use status::{ObserveCounts, RobotStatus, StatusError};
pub use stepped::{
    deliver_step_actions, observe_command, request_frames, Earlier, EarlierState, Slotted,
    StepAttempt, StepDone, StepDriver, StepSink, StepStats, Stepper, MAX_EARLIER_FRAMES,
};
