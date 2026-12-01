//! Robot SDK of the Reactor client, built on [`reactor_core`].
//!
//! A robot sends what it observes — camera frames and its state — to a policy
//! model, and receives actions back. Every observation carries one stamp,
//! `capture_time_us`, read from the robot's [`Clock`] when the observation was
//! captured; the model pairs frames and state by that stamp, and every action
//! it returns names the stamp of the observation it came from.

pub mod capture;
pub mod clock;

pub use capture::{Capture, CaptureError, CapturedFrame, Image, PixelFormat};
pub use clock::Clock;
