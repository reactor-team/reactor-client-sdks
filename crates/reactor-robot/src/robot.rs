//! The robot's side of a session: connect, publish the cameras, capture,
//! send.
//!
//! A robot only sends. It publishes the model's camera inputs and resumes
//! none of the model's outputs, so the runtime, which starts every output
//! paused, never spends bandwidth on media the robot would throw away.

use std::sync::{Arc, Mutex};

use reactor_core::error::CoreError;
use reactor_core::protocol::session::{TrackCapability, TrackDirection, TrackKind};
use reactor_core::reactor::{ConnectOptions, Reactor, ReactorDeps};
use reactor_core::state::ReactorStatus;
use reactor_core::SharedPeer;

use crate::actions::{Actions, ActionsDelivery};
use crate::capture::Capture;
use crate::clock::Clock;
use crate::config::RobotConfig;
use crate::send::{send_observe, CameraSendStats, FrameQueues, FrameSink, SendError};

/// Why a [`Robot`] did not connect.
///
/// A robot that failed to connect is disconnected again, and may connect
/// anew.
#[derive(Debug, thiserror::Error)]
pub enum RobotError {
    /// The core client failed: the session, the transport or a publish.
    #[error(transparent)]
    Core(#[from] CoreError),
    /// A camera in [`RobotConfig::cameras`] is not a video input of the model.
    #[error("the model has no camera {camera:?}; its cameras are {available:?}")]
    UnknownCamera {
        /// The camera that was asked for.
        camera: String,
        /// The video inputs the model declares.
        available: Vec<String>,
    },
}

/// A robot connected to a policy model.
///
/// Created with [`Robot::new`] on the host's transport, then connected with
/// [`Robot::connect`]. The host feeds its transport's events to
/// [`Robot::reactor`], as with any core client, from before `connect` until
/// after [`Robot::disconnect`].
pub struct Robot {
    reactor: Arc<Reactor>,
    peer: SharedPeer,
    config: RobotConfig,
    clock: Clock,
    /// One send queue per published camera, while connected.
    queues: Mutex<Option<FrameQueues>>,
    /// The thread that hands the policy's actions to the robot.
    actions: ActionsDelivery,
}

impl Robot {
    /// A robot that is not connected yet.
    pub fn new(deps: ReactorDeps, config: RobotConfig) -> Self {
        let peer = deps.peer.clone();
        let reactor = Arc::new(Reactor::new(deps, config.reactor_options()));
        let actions = ActionsDelivery::start(reactor.subscribe());
        Self {
            reactor,
            peer,
            config,
            clock: Clock::new(),
            queues: Mutex::new(None),
            actions,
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
    /// [`Robot::send_stats`]. Nothing tells yet which actions answered the
    /// capture.
    ///
    /// # Errors
    ///
    /// [`SendError::NotConnected`] before [`Robot::connect`] succeeds or once
    /// the session is no longer ready, and [`SendError::UnknownCamera`] for a
    /// frame of a camera the robot did not publish; either way nothing of the
    /// capture was sent. [`SendError::Core`] when the data channel refused the
    /// state, or it is larger than a message may be; the state is sent before
    /// the frames are queued, so none of them was either.
    pub fn send(&self, capture: Capture) -> Result<(), SendError> {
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
        let (frames, state) = capture.into_parts();
        // The state goes first: its send is the one step left that can fail,
        // and a failure then leaves none of the capture's frames queued.
        if let Some(state) = state {
            send_observe(&self.peer, capture_time_us, &state)?;
        }
        for frame in frames {
            queues.enqueue(frame);
        }
        drop(guard);
        Ok(())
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
    ///
    /// The callback may be set before [`Robot::connect`], and stays set across
    /// connections.
    pub fn on_actions(&self, callback: impl Fn(Actions) + Send + Sync + 'static) {
        self.actions.set(Arc::new(callback));
    }

    /// The session this robot is connected to, if any.
    pub fn session_id(&self) -> Option<String> {
        self.reactor.session_id()
    }

    /// Starts a session of the model, waits until it is ready, and publishes
    /// the cameras.
    ///
    /// The offer carries every input of the model `sendonly` and every output
    /// `recvonly`, and no output is resumed, so no media reaches the robot.
    /// The cameras are published once the session is ready: those in
    /// [`RobotConfig::cameras`], or every video input of the model when that
    /// is empty.
    ///
    /// # Errors
    ///
    /// [`RobotError::Core`] when the session, the transport or a publish
    /// fails, including when the runtime started the session in another mode
    /// than [`RobotConfig::mode`], and when the operating system cannot start
    /// a camera's send thread. [`RobotError::UnknownCamera`] when a camera
    /// asked for is not a video input of the model. Either way the robot is
    /// disconnected again.
    pub async fn connect(&self) -> Result<(), RobotError> {
        self.reactor
            .connect(ConnectOptions {
                auto_resume_tracks: Some(false),
                ..Default::default()
            })
            .await?;
        match self.publish_cameras().await {
            Ok(cameras) => {
                let sink = Arc::clone(&self.reactor) as Arc<dyn FrameSink>;
                match FrameQueues::try_start(&cameras, sink) {
                    Ok(queues) => {
                        *self.queues.lock().unwrap() = Some(queues);
                        Ok(())
                    }
                    Err(error) => {
                        let _ = self.reactor.disconnect(false).await;
                        Err(RobotError::Core(CoreError::InvalidState(format!(
                            "could not start a camera's send thread: {error}"
                        ))))
                    }
                }
            }
            Err(error) => {
                let _ = self.reactor.disconnect(false).await;
                Err(error)
            }
        }
    }

    /// Ends the session this robot created, or leaves the one it joined.
    pub async fn disconnect(&self) {
        self.queues.lock().unwrap().take();
        let _ = self.reactor.disconnect(false).await;
    }

    async fn publish_cameras(&self) -> Result<Vec<String>, RobotError> {
        let cameras = select_cameras(&self.reactor.tracks(), &self.config.cameras)?;
        for camera in &cameras {
            self.reactor.publish_track(camera).await?;
        }
        Ok(cameras)
    }
}

/// The cameras to publish: those `wanted`, or every video input of `tracks`
/// when `wanted` is empty, in the order `tracks` declares them.
fn select_cameras(
    tracks: &[TrackCapability],
    wanted: &[String],
) -> Result<Vec<String>, RobotError> {
    let available: Vec<String> = tracks
        .iter()
        .filter(|t| t.kind == TrackKind::Video && t.direction == TrackDirection::Sendonly)
        .map(|t| t.name.clone())
        .collect();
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
