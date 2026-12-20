//! Camera sources: readers for [`Robot::camera`] that the SDK provides, for a
//! camera whose frames do not come from a call the robot makes at each tick.
//!
//! * [`push()`]: the camera's driver hands each frame over as it arrives,
//!   from any thread, with its stamp; each capture takes the newest one, once,
//!   and only while it is fresh ([`push`](mod@self::push)).
//! * `v4l2()`: a Linux camera, read by the SDK on a thread of its own and
//!   converted to RGB8, whose frames each capture takes as from a push
//!   source ([`v4l2`](mod@self::v4l2)). Linux only.
//! * `realsense()`: the color stream of an Intel RealSense camera, read
//!   through librealsense on a thread of its own, whose frames each capture
//!   takes as from a push source under the camera's stamp converted to the
//!   robot's clock ([`realsense`](mod@self::realsense)). Needs the
//!   `realsense` feature.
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
pub mod realsense;
pub mod v4l2;

pub use push::{push, PushError, PushSource, PushStats, DEFAULT_PUSH_MAX_AGE_MS};
#[cfg(feature = "realsense")]
pub use realsense::{realsense, RealSenseConfig, RealSenseError};
pub use realsense::{
    RealSenseSource, RealSenseStats, RealSenseStream, DEFAULT_REALSENSE_FPS, DEFAULT_REALSENSE_SIZE,
};
pub use v4l2::{convert_to_rgb8, ConvertError, V4l2PixelFormat};
#[cfg(all(target_os = "linux", target_pointer_width = "64"))]
pub use v4l2::{v4l2, V4l2Config, V4l2Error, V4l2Source, V4l2Stats, DEFAULT_V4L2_BUFFERS};
