//! A RealSense source: the color stream of an Intel RealSense camera, read
//! through librealsense on a thread of the SDK's own.
//!
//! `realsense(serial, stream)` names a camera by its serial number and the stream to read
//! ([`RealSenseStream::Color`], the only one so far). Opening it starts a
//! librealsense pipeline on that camera's color stream at a fixed size and
//! rate, asking for RGB8, and reads it on a thread of its own. Each frame is
//! kept as the source's newest, with the semantics of a
//! [push source](mod@super::push): each capture takes the newest frame, once,
//! while it is fresh, and sends it under the frame's own stamp.
//!
//! * **Stamps.** librealsense stamps each frame in milliseconds, in one of
//!   three domains. *Global time*, the default on D400 cameras, is the
//!   camera's hardware clock mapped onto the host's wall clock; *system time*
//!   is the host's wall clock when the frame arrived. Both are converted to
//!   the robot's [`Clock`] with [`Clock::from_system_ns`], keeping the
//!   frame's age. A frame stamped on the camera's *hardware clock* alone,
//!   which has no relation to the host's, is stamped when the SDK dequeued
//!   it instead, and counted in [`RealSenseStats::device_clock`].
//! * **Formats.** Frames come as RGB8. Should librealsense hand over BGR8,
//!   YUYV, UYVY or Y8 instead, they are converted as a
//!   [V4L2 frame](super::convert_to_rgb8) is; any other format, and a frame
//!   shorter than its rows, is dropped and counted in
//!   [`RealSenseStats::damaged`], as is a frame whose host-clock timestamp
//!   is not finite or is negative.
//! * **Lifetime.** Reading starts when the source opens and stops when the
//!   source and every reader taken from it are dropped, which stops the
//!   pipeline. A camera that fails while streaming, unplugged for instance,
//!   ends the reading: every later read is a miss, and
//!   [`RealSenseSource::failure`] says why.
//!
//! Opening a camera needs librealsense 2.50 or newer, linked as
//! `realsense2`, and the crate's `realsense` feature, off by default:
//! `realsense`, `RealSenseConfig` and `RealSenseError` exist only with it, so a build without the feature needs no librealsense at all. On a
//! system where the library is not on the linker's default path, name its
//! directory with `RUSTFLAGS="-L <dir>"`.
//!
//! [`Clock`]: crate::Clock
//! [`Clock::from_system_ns`]: crate::Clock::from_system_ns

// Without the `realsense` feature only the tests start a source, from
// recorded frames.
#![cfg_attr(not(feature = "realsense"), allow(dead_code))]

use std::os::raw::c_int;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;

use super::push::{PushSource, PushStats};
use super::v4l2::{convert_to_rgb8, V4l2PixelFormat};
use crate::capture::Image;
use crate::clock::Clock;
use crate::run::CameraFrame;

#[cfg(feature = "realsense")]
pub use device::{realsense, RealSenseConfig, RealSenseError};

/// The size a camera is opened at unless the source sets its own with
/// `RealSenseConfig::size`: 640 x 480, which every D400 color sensor
/// offers.
pub const DEFAULT_REALSENSE_SIZE: (u32, u32) = (640, 480);

/// The frame rate a camera is opened at unless the source sets its own with
/// `RealSenseConfig::fps`.
pub const DEFAULT_REALSENSE_FPS: u32 = 30;

/// How long the reading thread waits for a frame before it looks again
/// whether to stop: the longest a drop of the source waits for it.
const POLL_MS: u32 = 100;

/// The `rs2_format` codes the source converts.
const RS2_FORMAT_YUYV: c_int = 4;
const RS2_FORMAT_RGB8: c_int = 5;
const RS2_FORMAT_BGR8: c_int = 6;
const RS2_FORMAT_Y8: c_int = 9;
const RS2_FORMAT_UYVY: c_int = 14;

/// The `rs2_timestamp_domain` codes.
const RS2_TIMESTAMP_DOMAIN_SYSTEM_TIME: c_int = 1;
const RS2_TIMESTAMP_DOMAIN_GLOBAL_TIME: c_int = 2;

/// A stream of a RealSense camera the source reads.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub enum RealSenseStream {
    /// The color sensor's stream, as RGB8.
    #[default]
    Color,
}

/// What a [`RealSenseSource`] did so far.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RealSenseStats {
    /// Frames of the stream librealsense delivered.
    pub received: u64,
    /// Frames dropped as damaged: in a format the SDK does not convert,
    /// shorter than their rows, that librealsense could not describe, or
    /// stamped on the host's clock with a timestamp that is not finite or is
    /// negative.
    pub damaged: u64,
    /// Frames stamped when the SDK dequeued them, because the camera stamped
    /// them on its own hardware clock rather than on the host's.
    pub device_clock: u64,
    /// What the converted frames went through, as a push source's.
    pub push: PushStats,
}

#[derive(Default)]
struct Shared {
    received: AtomicU64,
    damaged: AtomicU64,
    device_clock: AtomicU64,
    failure: Mutex<Option<String>>,
}

/// One frame of the stream, as librealsense describes it.
struct ColorFrame<'a> {
    /// The `rs2_format` code.
    format: c_int,
    width: u32,
    height: u32,
    /// Bytes from one row to the next.
    stride: usize,
    data: &'a [u8],
    /// The frame's stamp, in milliseconds in `domain`.
    timestamp_ms: f64,
    /// The `rs2_timestamp_domain` code.
    domain: c_int,
}

/// Where the reading thread gets its frames: the camera's pipeline, or
/// recorded frames in tests.
trait Frames: Send + 'static {
    /// Waits up to `timeout_ms` for the next frames, handing each frame of
    /// the stream to `each`, or `None` for one librealsense could not
    /// describe. `Ok(false)` when none came in time; an error ends the
    /// reading.
    fn next(
        &mut self,
        timeout_ms: u32,
        each: &mut dyn FnMut(Option<&ColorFrame<'_>>),
    ) -> Result<bool, String>;
}

/// The reading thread, stopped and joined when the last handle on the
/// source goes.
struct Running {
    stop: Arc<AtomicBool>,
    thread: Mutex<Option<JoinHandle<()>>>,
}

impl Drop for Running {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        let thread = self
            .thread
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take();
        if let Some(thread) = thread {
            // A panic on the thread has been reported already.
            let _ = thread.join();
        }
    }
}

/// A RealSense stream being read, whose newest frame each capture takes. See
/// the [module](self).
///
/// Cloning it gives another handle on the same stream. The camera is read
/// until the last handle, and the last reader taken from one, is dropped.
#[derive(Clone)]
pub struct RealSenseSource {
    push: PushSource,
    shared: Arc<Shared>,
    running: Arc<Running>,
    serial: String,
    stream: RealSenseStream,
    width: u32,
    height: u32,
}

impl RealSenseSource {
    /// Starts reading `frames` on a thread of its own.
    fn start(
        frames: impl Frames,
        push: PushSource,
        serial: String,
        stream: RealSenseStream,
        (width, height): (u32, u32),
    ) -> std::io::Result<Self> {
        let shared = Arc::new(Shared::default());
        let stop = Arc::new(AtomicBool::new(false));
        let thread = {
            let push = push.clone();
            let shared = Arc::clone(&shared);
            let stop = Arc::clone(&stop);
            let mut frames = frames;
            std::thread::Builder::new()
                .name("reactor-realsense".into())
                .spawn(move || read_frames(&mut frames, &push, &shared, &stop, Clock::new()))?
        };
        Ok(Self {
            push,
            shared,
            running: Arc::new(Running {
                stop,
                thread: Mutex::new(Some(thread)),
            }),
            serial,
            stream,
            width,
            height,
        })
    }

    /// The camera reader of this source, for [`Robot::camera`] or
    /// [`Readers::camera`]: each read takes the newest frame, as
    /// [`PushSource::take`]. It keeps the camera read while it lives.
    ///
    /// [`Robot::camera`]: crate::Robot::camera
    /// [`Readers::camera`]: crate::Readers::camera
    pub fn reader(&self) -> impl FnMut() -> Option<CameraFrame> + Send + 'static {
        let push = self.push.clone();
        let running = Arc::clone(&self.running);
        move || {
            let _keep = &running;
            push.take()
        }
    }

    /// Takes the newest frame now, as a reader does.
    pub fn take(&self) -> Option<CameraFrame> {
        self.push.take()
    }

    /// The serial number the camera was opened by; empty when the source
    /// took the first camera found.
    pub fn serial(&self) -> &str {
        &self.serial
    }

    /// The stream read.
    pub fn stream(&self) -> RealSenseStream {
        self.stream
    }

    /// The frames' width in pixels, as asked of the camera.
    pub fn width(&self) -> u32 {
        self.width
    }

    /// The frames' height in pixels, as asked of the camera.
    pub fn height(&self) -> u32 {
        self.height
    }

    /// What the source did so far.
    pub fn stats(&self) -> RealSenseStats {
        RealSenseStats {
            received: self.shared.received.load(Ordering::Relaxed),
            damaged: self.shared.damaged.load(Ordering::Relaxed),
            device_clock: self.shared.device_clock.load(Ordering::Relaxed),
            push: self.push.stats(),
        }
    }

    /// Why the camera stopped being read, when it failed while streaming;
    /// `None` while it is read.
    pub fn failure(&self) -> Option<String> {
        self.shared
            .failure
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }
}

/// Reads `frames` until `stop`, converting each frame and pushing it.
fn read_frames(
    frames: &mut dyn Frames,
    push: &PushSource,
    shared: &Shared,
    stop: &AtomicBool,
    clock: Clock,
) {
    while !stop.load(Ordering::Relaxed) {
        let result = frames.next(POLL_MS, &mut |frame| {
            shared.received.fetch_add(1, Ordering::Relaxed);
            let Some(frame) = frame else {
                shared.damaged.fetch_add(1, Ordering::Relaxed);
                return;
            };
            let Some(rgb) = to_rgb8(frame) else {
                shared.damaged.fetch_add(1, Ordering::Relaxed);
                return;
            };
            let on_host = matches!(
                frame.domain,
                RS2_TIMESTAMP_DOMAIN_SYSTEM_TIME | RS2_TIMESTAMP_DOMAIN_GLOBAL_TIME
            );
            let stamp = if on_host {
                // A host-domain stamp that is not a time at all is damage,
                // not the camera's own clock.
                let Some(system_ns) = host_stamp_ns(frame.domain, frame.timestamp_ms) else {
                    shared.damaged.fetch_add(1, Ordering::Relaxed);
                    return;
                };
                clock.from_system_ns(system_ns)
            } else {
                shared.device_clock.fetch_add(1, Ordering::Relaxed);
                clock.now_us()
            };
            let image = Image::rgb8(frame.width, frame.height, &rgb);
            // A refused frame is counted in the push stats.
            let _ = push.push(image, stamp);
        });
        if let Err(failure) = result {
            log::warn!("realsense source stopped: {failure}");
            *shared
                .failure
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(failure);
            return;
        }
    }
}

/// The frame as RGB8, rows with no padding; `None` for a format the SDK
/// does not convert or a frame shorter than its rows.
fn to_rgb8(frame: &ColorFrame<'_>) -> Option<Vec<u8>> {
    let format = match frame.format {
        RS2_FORMAT_RGB8 => V4l2PixelFormat::Rgb24,
        RS2_FORMAT_BGR8 => V4l2PixelFormat::Bgr24,
        RS2_FORMAT_YUYV => V4l2PixelFormat::Yuyv,
        RS2_FORMAT_UYVY => V4l2PixelFormat::Uyvy,
        RS2_FORMAT_Y8 => V4l2PixelFormat::Grey,
        _ => return None,
    };
    let mut rgb = Vec::new();
    convert_to_rgb8(
        format,
        frame.width,
        frame.height,
        frame.stride,
        frame.data,
        &mut rgb,
    )
    .ok()?;
    Some(rgb)
}

/// The frame's stamp on the host's wall clock, in nanoseconds since the Unix
/// epoch; `None` for a stamp on the camera's own clock, or one that is not a
/// number.
fn host_stamp_ns(domain: c_int, timestamp_ms: f64) -> Option<i64> {
    let on_host = matches!(
        domain,
        RS2_TIMESTAMP_DOMAIN_SYSTEM_TIME | RS2_TIMESTAMP_DOMAIN_GLOBAL_TIME
    );
    if !on_host || !timestamp_ms.is_finite() || timestamp_ms < 0.0 {
        return None;
    }
    // Saturates far past any wall clock.
    Some((timestamp_ms * 1e6).round() as i64)
}

#[cfg(feature = "realsense")]
mod device {
    use std::ffi::{CStr, CString};
    use std::os::raw::c_int;
    use std::ptr;

    use super::sys;
    use super::{
        ColorFrame, Frames, RealSenseSource, RealSenseStream, DEFAULT_REALSENSE_FPS,
        DEFAULT_REALSENSE_SIZE, RS2_FORMAT_RGB8,
    };
    use crate::sources::push::{PushSource, DEFAULT_PUSH_MAX_AGE_MS};

    /// The librealsense API the bindings were written against, 2.50.0, as
    /// `RS2_API_VERSION` encodes it; any 2.x from 2.50 on accepts it.
    const API_VERSION: c_int = 2 * 10_000 + 50 * 100;

    const RS2_STREAM_COLOR: c_int = 2;

    /// Why a RealSense camera could not be opened.
    #[derive(Debug, thiserror::Error)]
    pub enum RealSenseError {
        /// The serial number holds a NUL byte.
        #[error("serial number {serial:?} holds a NUL byte")]
        InvalidSerial {
            /// The serial number given.
            serial: String,
        },
        /// A librealsense call failed: no camera with that serial number, a
        /// camera that is busy or does not stream the size and rate asked,
        /// or a library older than 2.50.
        #[error("{call} failed: {message}")]
        Library {
            /// The librealsense function.
            call: &'static str,
            /// What librealsense said.
            message: String,
        },
        /// The reading thread could not start.
        #[error("cannot start reading the camera: {0}")]
        Spawn(#[source] std::io::Error),
    }

    /// How to open a RealSense camera, from [`realsense`];
    /// [`open`](Self::open) opens it.
    #[derive(Debug, Clone)]
    pub struct RealSenseConfig {
        serial: String,
        stream: RealSenseStream,
        width: u32,
        height: u32,
        fps: u32,
        max_age_ms: u64,
    }

    /// The `stream` of the RealSense camera whose serial number is `serial`,
    /// or of the first camera found when `serial` is empty, read at
    /// [`DEFAULT_REALSENSE_SIZE`] and [`DEFAULT_REALSENSE_FPS`], with frames
    /// stale past [`DEFAULT_PUSH_MAX_AGE_MS`]. Nothing is opened until
    /// [`RealSenseConfig::open`].
    ///
    /// ```no_run
    /// # use reactor_robot::{sources, Robot};
    /// # fn register(robot: &Robot) -> Result<(), sources::RealSenseError> {
    /// let scene = sources::realsense("123622270882", sources::RealSenseStream::Color).open()?;
    /// robot.camera("scene", scene.reader());
    /// # Ok(())
    /// # }
    /// ```
    pub fn realsense(serial: impl Into<String>, stream: RealSenseStream) -> RealSenseConfig {
        let (width, height) = DEFAULT_REALSENSE_SIZE;
        RealSenseConfig {
            serial: serial.into(),
            stream,
            width,
            height,
            fps: DEFAULT_REALSENSE_FPS,
            max_age_ms: DEFAULT_PUSH_MAX_AGE_MS,
        }
    }

    impl RealSenseConfig {
        /// Reads the stream at `width` x `height`, which the camera must
        /// offer at the rate asked, or [`open`](Self::open) fails.
        pub fn size(mut self, width: u32, height: u32) -> Self {
            self.width = width;
            self.height = height;
            self
        }

        /// Reads the stream at `fps` frames per second, which the camera
        /// must offer at the size asked, or [`open`](Self::open) fails.
        pub fn fps(mut self, fps: u32) -> Self {
            self.fps = fps;
            self
        }

        /// Frames older than `max_age_ms` when a capture reads them are
        /// stale, as with [`PushSource::max_age_ms`].
        pub fn max_age_ms(mut self, max_age_ms: u64) -> Self {
            self.max_age_ms = max_age_ms;
            self
        }

        /// Starts the camera's pipeline on the stream and starts reading it.
        ///
        /// # Errors
        ///
        /// [`RealSenseError::InvalidSerial`] for a serial number with a NUL
        /// byte, [`RealSenseError::Library`] when librealsense cannot start
        /// the stream (no camera with that serial number, one that is busy
        /// or does not offer the size and rate asked, or a library older
        /// than 2.50), and [`RealSenseError::Spawn`] when the reading thread
        /// cannot start. The camera is released again.
        pub fn open(self) -> Result<RealSenseSource, RealSenseError> {
            let pipeline = Pipeline::start(&self)?;
            let push = PushSource::new().max_age_ms(self.max_age_ms);
            RealSenseSource::start(
                pipeline,
                push,
                self.serial,
                self.stream,
                (self.width, self.height),
            )
            .map_err(RealSenseError::Spawn)
        }
    }

    /// Calls `f` with a place for a librealsense error, and turns one into
    /// the error's message.
    fn call<T>(f: impl FnOnce(*mut *mut sys::rs2_error) -> T) -> Result<T, String> {
        let mut error = ptr::null_mut();
        let value = f(&mut error);
        if error.is_null() {
            return Ok(value);
        }
        // SAFETY: `error` came from librealsense and is freed once, after
        // its message is copied.
        let message = unsafe {
            let text = sys::rs2_get_error_message(error);
            let message = if text.is_null() {
                String::from("no message")
            } else {
                CStr::from_ptr(text).to_string_lossy().into_owned()
            };
            sys::rs2_free_error(error);
            message
        };
        Err(message)
    }

    /// [`call`] for a call whose error the source counts rather than
    /// reports.
    fn quiet<T>(f: impl FnOnce(*mut *mut sys::rs2_error) -> T) -> Option<T> {
        call(f).ok()
    }

    fn library(call_name: &'static str) -> impl FnOnce(String) -> RealSenseError {
        move |message| RealSenseError::Library {
            call: call_name,
            message,
        }
    }

    fn dimension(value: u32) -> c_int {
        c_int::try_from(value).unwrap_or(c_int::MAX)
    }

    /// A started librealsense pipeline, stopped and freed when dropped.
    struct Pipeline {
        context: *mut sys::rs2_context,
        pipeline: *mut sys::rs2_pipeline,
        profile: *mut sys::rs2_pipeline_profile,
    }

    // SAFETY: librealsense's context and pipeline may be used from any
    // thread; the reading thread is the only one using them once started.
    unsafe impl Send for Pipeline {}

    impl Pipeline {
        fn start(config: &RealSenseConfig) -> Result<Self, RealSenseError> {
            let serial =
                CString::new(config.serial.clone()).map_err(|_| RealSenseError::InvalidSerial {
                    serial: config.serial.clone(),
                })?;
            let stream = match config.stream {
                RealSenseStream::Color => RS2_STREAM_COLOR,
            };
            // SAFETY: every pointer passed is either from librealsense and
            // alive, or null where the API takes null. `this` owns what is
            // created so far and frees it on an early return.
            unsafe {
                let context = call(|e| sys::rs2_create_context(API_VERSION, e))
                    .map_err(library("rs2_create_context"))?;
                let mut this = Pipeline {
                    context,
                    pipeline: ptr::null_mut(),
                    profile: ptr::null_mut(),
                };
                this.pipeline = call(|e| sys::rs2_create_pipeline(context, e))
                    .map_err(library("rs2_create_pipeline"))?;
                let rs_config =
                    call(|e| sys::rs2_create_config(e)).map_err(library("rs2_create_config"))?;
                let started = (|| {
                    if !config.serial.is_empty() {
                        call(|e| sys::rs2_config_enable_device(rs_config, serial.as_ptr(), e))
                            .map_err(library("rs2_config_enable_device"))?;
                    }
                    call(|e| {
                        sys::rs2_config_enable_stream(
                            rs_config,
                            stream,
                            -1,
                            dimension(config.width),
                            dimension(config.height),
                            RS2_FORMAT_RGB8,
                            dimension(config.fps),
                            e,
                        )
                    })
                    .map_err(library("rs2_config_enable_stream"))?;
                    call(|e| sys::rs2_pipeline_start_with_config(this.pipeline, rs_config, e))
                        .map_err(library("rs2_pipeline_start_with_config"))
                })();
                sys::rs2_delete_config(rs_config);
                this.profile = started?;
                Ok(this)
            }
        }
    }

    impl Drop for Pipeline {
        fn drop(&mut self) {
            // SAFETY: each pointer is from librealsense, freed once here.
            unsafe {
                if !self.profile.is_null() {
                    // A pipeline that already failed may refuse to stop.
                    let _ = call(|e| sys::rs2_pipeline_stop(self.pipeline, e));
                    sys::rs2_delete_pipeline_profile(self.profile);
                }
                if !self.pipeline.is_null() {
                    sys::rs2_delete_pipeline(self.pipeline);
                }
                sys::rs2_delete_context(self.context);
            }
        }
    }

    /// A frame librealsense handed over, released when dropped.
    struct Frame(*mut sys::rs2_frame);

    impl Drop for Frame {
        fn drop(&mut self) {
            // SAFETY: the frame is from librealsense, released once here.
            unsafe { sys::rs2_release_frame(self.0) }
        }
    }

    impl Frame {
        /// The frame's stream and format, as `rs2_stream` and `rs2_format`
        /// codes; `None` when librealsense cannot tell.
        fn profile(&self) -> Option<(c_int, c_int)> {
            // SAFETY: the frame is alive; the profile is owned by it.
            unsafe {
                let profile = quiet(|e| sys::rs2_get_frame_stream_profile(self.0, e))?;
                let (mut stream, mut format, mut index, mut unique, mut rate) = (0, 0, 0, 0, 0);
                quiet(|e| {
                    sys::rs2_get_stream_profile_data(
                        profile,
                        &mut stream,
                        &mut format,
                        &mut index,
                        &mut unique,
                        &mut rate,
                        e,
                    )
                })?;
                Some((stream, format))
            }
        }

        /// The frame, in `format`, as the source reads it; `None` when
        /// librealsense cannot describe it. Borrows the frame's pixels.
        fn describe(&self, format: c_int) -> Option<ColorFrame<'_>> {
            let frame = self.0;
            // SAFETY: the frame is alive while its data is borrowed, and
            // librealsense gives `size` readable bytes at `data`.
            unsafe {
                let data = quiet(|e| sys::rs2_get_frame_data(frame, e))?;
                let size = quiet(|e| sys::rs2_get_frame_data_size(frame, e))?;
                let width = quiet(|e| sys::rs2_get_frame_width(frame, e))?;
                let height = quiet(|e| sys::rs2_get_frame_height(frame, e))?;
                let stride = quiet(|e| sys::rs2_get_frame_stride_in_bytes(frame, e))?;
                let timestamp_ms = quiet(|e| sys::rs2_get_frame_timestamp(frame, e))?;
                let domain = quiet(|e| sys::rs2_get_frame_timestamp_domain(frame, e))?;
                if data.is_null() {
                    return None;
                }
                let data =
                    std::slice::from_raw_parts(data.cast::<u8>(), usize::try_from(size).ok()?);
                Some(ColorFrame {
                    format,
                    width: u32::try_from(width).ok()?,
                    height: u32::try_from(height).ok()?,
                    stride: usize::try_from(stride).ok()?,
                    data,
                    timestamp_ms,
                    domain,
                })
            }
        }
    }

    impl Frames for Pipeline {
        fn next(
            &mut self,
            timeout_ms: u32,
            each: &mut dyn FnMut(Option<&ColorFrame<'_>>),
        ) -> Result<bool, String> {
            let mut output = ptr::null_mut();
            // SAFETY: the pipeline is started; `output` receives a frame we
            // own when the call returns non-zero.
            let got = call(|e| unsafe {
                sys::rs2_pipeline_try_wait_for_frames(self.pipeline, &mut output, timeout_ms, e)
            })
            .map_err(|message| format!("rs2_pipeline_try_wait_for_frames failed: {message}"))?;
            if got == 0 || output.is_null() {
                return Ok(false);
            }
            let set = Frame(output);
            // A frame set holds one frame per stream the pipeline reads; a
            // lone frame is not a set and reads as one.
            // SAFETY: the set is alive; each frame extracted is ours.
            let count = quiet(|e| unsafe { sys::rs2_embedded_frames_count(set.0, e) });
            let frames = match count {
                Some(count) => (0..count)
                    .filter_map(|i| {
                        quiet(|e| unsafe { sys::rs2_extract_frame(set.0, i, e) })
                            .filter(|frame| !frame.is_null())
                            .map(Frame)
                    })
                    .collect(),
                None => vec![set],
            };
            for frame in &frames {
                match frame.profile() {
                    Some((RS2_STREAM_COLOR, format)) => each(frame.describe(format).as_ref()),
                    Some(_) => {}
                    None => each(None),
                }
            }
            Ok(true)
        }
    }
}

/// The part of the librealsense C API the source calls.
#[cfg(feature = "realsense")]
#[allow(non_camel_case_types)]
mod sys {
    use std::os::raw::{c_char, c_int, c_uint, c_void};

    macro_rules! opaque {
        ($($name:ident),*) => {$(
            #[repr(C)]
            pub struct $name {
                _private: [u8; 0],
            }
        )*};
    }

    opaque!(
        rs2_error,
        rs2_context,
        rs2_pipeline,
        rs2_pipeline_profile,
        rs2_config,
        rs2_frame,
        rs2_stream_profile
    );

    #[link(name = "realsense2")]
    extern "C" {
        pub fn rs2_get_error_message(error: *const rs2_error) -> *const c_char;
        pub fn rs2_free_error(error: *mut rs2_error);

        pub fn rs2_create_context(
            api_version: c_int,
            error: *mut *mut rs2_error,
        ) -> *mut rs2_context;
        pub fn rs2_delete_context(context: *mut rs2_context);

        pub fn rs2_create_pipeline(
            context: *mut rs2_context,
            error: *mut *mut rs2_error,
        ) -> *mut rs2_pipeline;
        pub fn rs2_delete_pipeline(pipeline: *mut rs2_pipeline);
        pub fn rs2_pipeline_start_with_config(
            pipeline: *mut rs2_pipeline,
            config: *mut rs2_config,
            error: *mut *mut rs2_error,
        ) -> *mut rs2_pipeline_profile;
        pub fn rs2_pipeline_stop(pipeline: *mut rs2_pipeline, error: *mut *mut rs2_error);
        pub fn rs2_delete_pipeline_profile(profile: *mut rs2_pipeline_profile);
        pub fn rs2_pipeline_try_wait_for_frames(
            pipeline: *mut rs2_pipeline,
            output: *mut *mut rs2_frame,
            timeout_ms: c_uint,
            error: *mut *mut rs2_error,
        ) -> c_int;

        pub fn rs2_create_config(error: *mut *mut rs2_error) -> *mut rs2_config;
        pub fn rs2_delete_config(config: *mut rs2_config);
        pub fn rs2_config_enable_device(
            config: *mut rs2_config,
            serial: *const c_char,
            error: *mut *mut rs2_error,
        );
        #[allow(clippy::too_many_arguments)]
        pub fn rs2_config_enable_stream(
            config: *mut rs2_config,
            stream: c_int,
            index: c_int,
            width: c_int,
            height: c_int,
            format: c_int,
            framerate: c_int,
            error: *mut *mut rs2_error,
        );

        pub fn rs2_embedded_frames_count(
            composite: *mut rs2_frame,
            error: *mut *mut rs2_error,
        ) -> c_int;
        pub fn rs2_extract_frame(
            composite: *mut rs2_frame,
            index: c_int,
            error: *mut *mut rs2_error,
        ) -> *mut rs2_frame;
        pub fn rs2_release_frame(frame: *mut rs2_frame);
        pub fn rs2_get_frame_data(
            frame: *const rs2_frame,
            error: *mut *mut rs2_error,
        ) -> *const c_void;
        pub fn rs2_get_frame_data_size(
            frame: *const rs2_frame,
            error: *mut *mut rs2_error,
        ) -> c_int;
        pub fn rs2_get_frame_width(frame: *const rs2_frame, error: *mut *mut rs2_error) -> c_int;
        pub fn rs2_get_frame_height(frame: *const rs2_frame, error: *mut *mut rs2_error) -> c_int;
        pub fn rs2_get_frame_stride_in_bytes(
            frame: *const rs2_frame,
            error: *mut *mut rs2_error,
        ) -> c_int;
        pub fn rs2_get_frame_timestamp(frame: *const rs2_frame, error: *mut *mut rs2_error) -> f64;
        pub fn rs2_get_frame_timestamp_domain(
            frame: *const rs2_frame,
            error: *mut *mut rs2_error,
        ) -> c_int;
        pub fn rs2_get_frame_stream_profile(
            frame: *const rs2_frame,
            error: *mut *mut rs2_error,
        ) -> *const rs2_stream_profile;
        pub fn rs2_get_stream_profile_data(
            profile: *const rs2_stream_profile,
            stream: *mut c_int,
            format: *mut c_int,
            index: *mut c_int,
            unique_id: *mut c_int,
            framerate: *mut c_int,
            error: *mut *mut rs2_error,
        );
    }
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;
    use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

    use super::*;

    /// One frame of the recorded fixture.
    #[derive(Clone)]
    struct Recorded {
        format: c_int,
        width: u32,
        height: u32,
        stride: usize,
        domain: c_int,
        timestamp_ms: f64,
        arrival_system_ms: f64,
        data: Vec<u8>,
        expected_rgb: Option<Vec<u8>>,
    }

    impl Recorded {
        fn frame(&self) -> ColorFrame<'_> {
            ColorFrame {
                format: self.format,
                width: self.width,
                height: self.height,
                stride: self.stride,
                data: &self.data,
                timestamp_ms: self.timestamp_ms,
                domain: self.domain,
            }
        }

        /// How old the frame was when it was dequeued, in microseconds.
        fn age_us(&self) -> i64 {
            ((self.arrival_system_ms - self.timestamp_ms) * 1_000.0).round() as i64
        }
    }

    fn session(name: &str) -> Vec<Recorded> {
        let fixture: serde_json::Value =
            serde_json::from_str(include_str!("../../tests/fixtures/realsense_color.json"))
                .expect("fixture is JSON");
        let bytes = |v: &serde_json::Value| -> Vec<u8> {
            v.as_array()
                .expect("byte array")
                .iter()
                .map(|b| u8::try_from(b.as_u64().expect("byte")).expect("byte"))
                .collect()
        };
        fixture["sessions"][name]
            .as_array()
            .expect("session")
            .iter()
            .map(|f| Recorded {
                format: f["format"].as_i64().unwrap() as c_int,
                width: f["width"].as_u64().unwrap() as u32,
                height: f["height"].as_u64().unwrap() as u32,
                stride: f["stride"].as_u64().unwrap() as usize,
                domain: f["domain"].as_i64().unwrap() as c_int,
                timestamp_ms: f["timestamp_ms"].as_f64().unwrap(),
                arrival_system_ms: f["arrival_system_ms"].as_f64().unwrap(),
                data: bytes(&f["data"]),
                expected_rgb: (!f["expected_rgb"].is_null()).then(|| bytes(&f["expected_rgb"])),
            })
            .collect()
    }

    fn system_now_ms() -> f64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("wall clock after 1970")
            .as_secs_f64()
            * 1_000.0
    }

    /// Replays recorded frames, one per wait, at the intervals they arrived
    /// at, each stamped now less its recorded age when its domain is on the
    /// host's clock; then fails with `failure`, or waits for nothing.
    struct Replay {
        frames: VecDeque<Recorded>,
        failure: Option<String>,
        /// When the first frame was handed over, and its recorded arrival.
        first: Option<(Instant, f64)>,
        /// The robot clock when each frame was handed over.
        handed_us: Arc<Mutex<Vec<i64>>>,
        stopped: Arc<AtomicBool>,
    }

    impl Frames for Replay {
        fn next(
            &mut self,
            timeout_ms: u32,
            each: &mut dyn FnMut(Option<&ColorFrame<'_>>),
        ) -> Result<bool, String> {
            let Some(mut recorded) = self.frames.pop_front() else {
                if let Some(failure) = self.failure.take() {
                    return Err(failure);
                }
                std::thread::sleep(Duration::from_millis(u64::from(timeout_ms.min(5))));
                return Ok(false);
            };
            let (start, first_ms) = *self
                .first
                .get_or_insert((Instant::now(), recorded.arrival_system_ms));
            let due = Duration::from_secs_f64((recorded.arrival_system_ms - first_ms) / 1_000.0);
            if let Some(wait) = due.checked_sub(start.elapsed()) {
                std::thread::sleep(wait);
            }
            if host_stamp_ns(recorded.domain, recorded.timestamp_ms).is_some() {
                recorded.timestamp_ms = system_now_ms() - recorded.age_us() as f64 / 1_000.0;
            }
            self.handed_us.lock().unwrap().push(Clock::new().now_us());
            each(Some(&recorded.frame()));
            Ok(true)
        }
    }

    impl Drop for Replay {
        fn drop(&mut self) {
            self.stopped.store(true, Ordering::Relaxed);
        }
    }

    struct Started {
        source: RealSenseSource,
        handed_us: Arc<Mutex<Vec<i64>>>,
        stopped: Arc<AtomicBool>,
    }

    fn replay(frames: Vec<Recorded>, failure: Option<&str>) -> Started {
        let handed_us = Arc::new(Mutex::new(Vec::new()));
        let stopped = Arc::new(AtomicBool::new(false));
        // The robot clock counts from its first reading; a frame older than
        // that would convert to a negative stamp.
        let clock = Clock::new();
        if let Some(young) = Duration::from_millis(100)
            .checked_sub(Duration::from_micros(clock.now_us().unsigned_abs()))
        {
            std::thread::sleep(young);
        }
        let replay = Replay {
            frames: frames.into(),
            failure: failure.map(String::from),
            first: None,
            handed_us: Arc::clone(&handed_us),
            stopped: Arc::clone(&stopped),
        };
        let source = RealSenseSource::start(
            replay,
            PushSource::new(),
            "123622270882".into(),
            RealSenseStream::Color,
            (4, 2),
        )
        .expect("thread starts");
        Started {
            source,
            handed_us,
            stopped,
        }
    }

    fn wait_until(what: &str, done: impl Fn() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(5);
        while !done() {
            assert!(Instant::now() < deadline, "timed out waiting for {what}");
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    #[test]
    fn every_recorded_frame_converts_to_the_rgb_it_shows() {
        for name in ["global_time", "system_time", "hardware_clock", "formats"] {
            for recorded in session(name) {
                assert_eq!(
                    to_rgb8(&recorded.frame()),
                    recorded.expected_rgb,
                    "frame of session {name} in format {}",
                    recorded.format
                );
            }
        }
    }

    #[test]
    fn global_and_system_time_are_on_the_host_clock() {
        for name in ["global_time", "system_time"] {
            for recorded in session(name) {
                let expected = (recorded.timestamp_ms * 1e6).round() as i64;
                assert_eq!(
                    host_stamp_ns(recorded.domain, recorded.timestamp_ms),
                    Some(expected)
                );
            }
        }
    }

    #[test]
    fn the_camera_hardware_clock_is_not_on_the_host_clock() {
        for recorded in session("hardware_clock") {
            assert_eq!(host_stamp_ns(recorded.domain, recorded.timestamp_ms), None);
        }
        assert_eq!(
            host_stamp_ns(RS2_TIMESTAMP_DOMAIN_GLOBAL_TIME, f64::NAN),
            None
        );
        assert_eq!(host_stamp_ns(RS2_TIMESTAMP_DOMAIN_GLOBAL_TIME, -1.0), None);
    }

    #[test]
    fn a_capture_takes_the_newest_frame_with_its_age_kept_on_the_robot_clock() {
        let frames = session("global_time");
        let newest = frames[2].clone();
        let started = replay(frames, None);
        let source = &started.source;
        wait_until("four frames", || source.stats().received == 4);
        let mut reader = source.reader();
        let frame = reader().expect("the newest frame is fresh");
        assert_eq!(Some(frame.data), newest.expected_rgb);
        assert_eq!((frame.width, frame.height), (4, 2));
        let handed_us = started.handed_us.lock().unwrap()[2];
        let stamp = frame.capture_time_us.expect("stamped");
        let expected = handed_us - newest.age_us();
        // The replay stamps the frame just before it reads the robot clock,
        // and the conversion reads both clocks a little later.
        assert!(
            (expected - 1_000..expected + 3_000).contains(&stamp),
            "stamp {stamp} is not {expected} within 3 ms"
        );
        assert!(reader().is_none(), "a frame is taken once");
        let stats = source.stats();
        assert_eq!(stats.damaged, 1, "the short frame");
        assert_eq!(stats.device_clock, 0);
        assert_eq!(stats.push.pushed, 3);
        assert_eq!(stats.push.overwritten, 2);
        assert_eq!(stats.push.taken, 1);
    }

    #[test]
    fn a_frame_on_the_camera_clock_is_stamped_when_it_arrives() {
        let started = replay(session("hardware_clock"), None);
        let source = &started.source;
        wait_until("the frame", || source.stats().received == 1);
        let frame = source.take().expect("fresh");
        let handed_us = started.handed_us.lock().unwrap()[0];
        let stamp = frame.capture_time_us.expect("stamped");
        assert!(
            (handed_us..handed_us + 3_000).contains(&stamp),
            "stamp {stamp} is not {handed_us} within 3 ms"
        );
        assert_eq!(source.stats().device_clock, 1);
    }

    #[test]
    fn an_invalid_global_time_stamp_is_damage_not_the_camera_clock() {
        let mut bad = session("global_time")[0].clone();
        assert_eq!(bad.domain, RS2_TIMESTAMP_DOMAIN_GLOBAL_TIME);
        bad.timestamp_ms = f64::NAN;
        let started = replay(vec![bad], None);
        let source = &started.source;
        wait_until("the damaged frame", || source.stats().damaged == 1);
        let stats = source.stats();
        assert_eq!(stats.damaged, 1);
        assert_eq!(stats.device_clock, 0);
        assert_eq!(stats.push.pushed, 0);
        assert!(
            source.take().is_none(),
            "a damaged frame is never handed out"
        );
    }

    #[test]
    fn a_camera_that_fails_ends_the_reading_and_says_why() {
        let started = replay(session("system_time"), Some("device disconnected"));
        let source = &started.source;
        wait_until("the failure", || source.failure().is_some());
        assert_eq!(source.failure().as_deref(), Some("device disconnected"));
        assert_eq!(source.stats().received, 1);
    }

    #[test]
    fn the_camera_is_read_until_the_source_and_its_readers_are_dropped() {
        let Started {
            source, stopped, ..
        } = replay(Vec::new(), None);
        assert_eq!(source.serial(), "123622270882");
        assert_eq!(source.stream(), RealSenseStream::Color);
        assert_eq!((source.width(), source.height()), (4, 2));
        let reader = source.reader();
        drop(source);
        std::thread::sleep(Duration::from_millis(20));
        assert!(!stopped.load(Ordering::Relaxed), "the reader keeps it read");
        drop(reader);
        assert!(stopped.load(Ordering::Relaxed));
    }
}
