//! Robot SDK of the Reactor client, built on [`reactor_core`].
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

pub mod actions;
pub mod capture;
pub mod clock;
pub mod config;
pub mod robot;
pub mod send;

pub use actions::{Actions, ActionsError, ActionsFailed, Chunk, PolicyMessage};
pub use capture::{Capture, CaptureError, CapturedFrame, Image, PixelFormat};
pub use clock::Clock;
pub use config::{Mode, RobotConfig};
pub use robot::{Robot, RobotError};
pub use send::{CameraSendStats, SendError, FRAME_QUEUE_DEPTH};
