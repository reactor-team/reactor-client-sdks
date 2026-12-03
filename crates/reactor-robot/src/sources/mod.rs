//! Camera sources: readers for [`Robot::camera`] that the SDK provides, for a
//! camera whose frames do not come from a call the robot makes at each tick.
//!
//! * [`push()`]: the camera's driver hands each frame over as it arrives,
//!   from any thread, with its stamp; each capture takes the newest one, once,
//!   and only while it is fresh ([`push`](mod@self::push)).
//!
//! A source is registered by its reader:
//!
//! ```no_run
//! # use reactor_robot::{sources, Robot};
//! # fn register(robot: &Robot) {
//! let scene = sources::push().max_age_ms(100);
//! robot.camera("scene", scene.reader());
//! // In the driver's callback, for each frame:
//! // scene.push(image, robot.clock().now_us())?;
//! # }
//! ```
//!
//! [`Robot::camera`]: crate::Robot::camera

pub mod push;

pub use push::{push, PushError, PushSource, PushStats, DEFAULT_PUSH_MAX_AGE_MS};
