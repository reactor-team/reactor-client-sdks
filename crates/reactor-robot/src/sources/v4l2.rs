//! A V4L2 source: a Linux camera read and converted to RGB8 in the SDK.
//!
//! [`v4l2`] opens a Video4Linux2 capture device (`/dev/video0`, a USB
//! camera, a `v4l2loopback` device) at a fixed size, and reads it on a thread
//! of its own, with memory-mapped buffers and no library besides the C one.
//! Each frame the device fills is converted to RGB8 on that thread and kept
//! as the source's newest, with the semantics of a
//! [push source](mod@super::push): each capture takes the newest frame, once,
//! while it is fresh, and sends it under the frame's own stamp.
//!
//! * **Formats.** The device is asked, in order, for RGB24, BGR24, YUYV,
//!   UYVY and GREY at the requested size, and the first it takes is kept
//!   ([`V4l2PixelFormat`]). A device that offers none of them, MJPEG only
//!   for instance, or not that size in any of them, fails to open. YUYV and
//!   UYVY convert with the BT.601 limited-range matrix, which is what USB
//!   video class cameras send ([`convert_to_rgb8`]).
//! * **Stamps.** A frame keeps the instant its driver stamped it, on the
//!   robot's [`Clock`], when the driver stamps on the monotonic clock, as
//!   most do; otherwise the instant the SDK dequeued it.
//! * **Lifetime.** Reading starts when the source opens and stops when the
//!   source and every reader taken from it are dropped, which closes the
//!   device. A device that fails while streaming, unplugged for instance,
//!   ends the reading: every later read is a miss, and
//!   [`V4l2Source::failure`] says why.
//!
//! Only Linux has V4L2: [`v4l2`] and [`V4l2Source`] exist on 64-bit Linux
//! only. The conversion is plain Rust and builds everywhere.
//!
//! [`Clock`]: crate::Clock

#[cfg(all(target_os = "linux", target_pointer_width = "64"))]
mod device;
#[cfg(all(target_os = "linux", target_pointer_width = "64"))]
mod sys;

#[cfg(all(target_os = "linux", target_pointer_width = "64"))]
pub use linux::{v4l2, V4l2Config, V4l2Error, V4l2Source, V4l2Stats, DEFAULT_V4L2_BUFFERS};

/// A pixel format a V4L2 device may send, which the SDK converts to RGB8.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum V4l2PixelFormat {
    /// `RGB3`: three bytes per pixel, red, green, blue.
    Rgb24,
    /// `BGR3`: three bytes per pixel, blue, green, red.
    Bgr24,
    /// `YUYV`: 4:2:2, two pixels in four bytes, Y0 U Y1 V.
    Yuyv,
    /// `UYVY`: 4:2:2, two pixels in four bytes, U Y0 V Y1.
    Uyvy,
    /// `GREY`: one byte of luma per pixel.
    Grey,
}

impl V4l2PixelFormat {
    /// The format's V4L2 fourcc code.
    pub fn fourcc(self) -> u32 {
        let code = match self {
            V4l2PixelFormat::Rgb24 => b"RGB3",
            V4l2PixelFormat::Bgr24 => b"BGR3",
            V4l2PixelFormat::Yuyv => b"YUYV",
            V4l2PixelFormat::Uyvy => b"UYVY",
            V4l2PixelFormat::Grey => b"GREY",
        };
        u32::from_le_bytes(*code)
    }

    /// The format of a V4L2 fourcc code; `None` for one the SDK does not
    /// convert.
    pub fn from_fourcc(fourcc: u32) -> Option<Self> {
        [
            V4l2PixelFormat::Rgb24,
            V4l2PixelFormat::Bgr24,
            V4l2PixelFormat::Yuyv,
            V4l2PixelFormat::Uyvy,
            V4l2PixelFormat::Grey,
        ]
        .into_iter()
        .find(|format| format.fourcc() == fourcc)
    }

    /// The bytes one row of `width` pixels takes, with no padding.
    pub fn min_bytes_per_line(self, width: u32) -> usize {
        let width = width as usize;
        match self {
            V4l2PixelFormat::Rgb24 | V4l2PixelFormat::Bgr24 => width * 3,
            V4l2PixelFormat::Yuyv | V4l2PixelFormat::Uyvy => width.div_ceil(2) * 4,
            V4l2PixelFormat::Grey => width,
        }
    }
}

/// Why a frame could not be converted.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ConvertError {
    /// The frame has a zero width or height.
    #[error("frame is empty ({width}x{height})")]
    Empty {
        /// Width in pixels.
        width: u32,
        /// Height in pixels.
        height: u32,
    },
    /// The row stride is shorter than one row of the format.
    #[error(
        "{bytes_per_line} bytes per line is less than the {needed} one row of {format:?} needs"
    )]
    ShortLine {
        /// The format.
        format: V4l2PixelFormat,
        /// The stride given.
        bytes_per_line: usize,
        /// The bytes one row needs.
        needed: usize,
    },
    /// The frame holds fewer bytes than its rows need: a short or damaged
    /// buffer.
    #[error("frame has {actual} bytes; {needed} are needed")]
    Short {
        /// The bytes the rows need.
        needed: usize,
        /// The bytes the frame holds.
        actual: usize,
    },
}

/// Converts one frame of `format` to RGB8, into `rgb`, which ends up holding
/// `width * height * 3` bytes, rows top to bottom with no padding.
///
/// `bytes_per_line` is the source's stride, as the device reports it; zero
/// means rows with no padding. The last row needs no padding after it.
/// YUYV and UYVY use the BT.601 limited-range matrix (Y in 16..=235); an odd
/// width takes its last pixel from the first half of the last pair. GREY
/// gives a grey RGB image.
///
/// # Errors
///
/// [`ConvertError::Empty`] for a zero width or height,
/// [`ConvertError::ShortLine`] for a stride shorter than a row, and
/// [`ConvertError::Short`] when `src` holds fewer bytes than the rows need.
/// `rgb` is left as it was.
pub fn convert_to_rgb8(
    format: V4l2PixelFormat,
    width: u32,
    height: u32,
    bytes_per_line: usize,
    src: &[u8],
    rgb: &mut Vec<u8>,
) -> Result<(), ConvertError> {
    if width == 0 || height == 0 {
        return Err(ConvertError::Empty { width, height });
    }
    let row = format.min_bytes_per_line(width);
    let stride = if bytes_per_line == 0 {
        row
    } else {
        bytes_per_line
    };
    if stride < row {
        return Err(ConvertError::ShortLine {
            format,
            bytes_per_line: stride,
            needed: row,
        });
    }
    let needed = stride * (height as usize - 1) + row;
    if src.len() < needed {
        return Err(ConvertError::Short {
            needed,
            actual: src.len(),
        });
    }
    let width = width as usize;
    rgb.clear();
    rgb.reserve(width * height as usize * 3);
    for line in src.chunks(stride).take(height as usize) {
        let line = &line[..row];
        match format {
            V4l2PixelFormat::Rgb24 => rgb.extend_from_slice(line),
            V4l2PixelFormat::Bgr24 => {
                for px in line.chunks_exact(3) {
                    rgb.extend_from_slice(&[px[2], px[1], px[0]]);
                }
            }
            V4l2PixelFormat::Grey => {
                for &y in line {
                    rgb.extend_from_slice(&[y, y, y]);
                }
            }
            V4l2PixelFormat::Yuyv | V4l2PixelFormat::Uyvy => {
                let mut left = width;
                for pair in line.chunks_exact(4) {
                    let (y0, u, y1, v) = match format {
                        V4l2PixelFormat::Yuyv => (pair[0], pair[1], pair[2], pair[3]),
                        _ => (pair[1], pair[0], pair[3], pair[2]),
                    };
                    rgb.extend_from_slice(&yuv_to_rgb(y0, u, v));
                    if left >= 2 {
                        rgb.extend_from_slice(&yuv_to_rgb(y1, u, v));
                    }
                    left = left.saturating_sub(2);
                }
            }
        }
    }
    Ok(())
}

/// One pixel from BT.601 limited-range YCbCr, in 8.8 fixed point.
fn yuv_to_rgb(y: u8, u: u8, v: u8) -> [u8; 3] {
    let c = 298 * (i32::from(y) - 16);
    let d = i32::from(u) - 128;
    let e = i32::from(v) - 128;
    let clamp = |x: i32| ((x + 128) >> 8).clamp(0, 255) as u8;
    [
        clamp(c + 409 * e),
        clamp(c - 100 * d - 208 * e),
        clamp(c + 516 * d),
    ]
}

#[cfg(all(target_os = "linux", target_pointer_width = "64"))]
mod linux {
    use std::io;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
    use std::sync::{Arc, Mutex};
    use std::thread::JoinHandle;

    use super::device::{Device, Meta};
    use super::{convert_to_rgb8, sys, V4l2PixelFormat};
    use crate::capture::PixelFormat;
    use crate::clock::Clock;
    use crate::run::CameraFrame;
    use crate::sources::push::{PushSource, PushStats, DEFAULT_PUSH_MAX_AGE_MS};

    /// The buffers a device is asked for unless the source sets its own with
    /// [`V4l2Config::buffers`]: four, enough for the driver to fill one while
    /// the SDK converts another.
    pub const DEFAULT_V4L2_BUFFERS: u32 = 4;

    /// How long the reading thread waits for a frame before it looks again
    /// whether to stop: the longest a drop of the source waits for it.
    const POLL_MS: i32 = 100;

    /// Why a V4L2 device could not be opened or read.
    #[derive(Debug, thiserror::Error)]
    pub enum V4l2Error {
        /// The device could not be opened: absent, or not readable by this
        /// user.
        #[error("cannot open {device}: {source}")]
        Open {
            /// The device's path.
            device: String,
            /// What the system said.
            #[source]
            source: io::Error,
        },
        /// The device does not capture video, or not with streaming I/O.
        #[error("{device} is not a video capture device with streaming I/O")]
        NotCapture {
            /// The device's path.
            device: String,
        },
        /// The device takes a format the SDK converts, but not at the size
        /// asked.
        #[error("{device} does not capture at {}x{}; it offers {}x{}", requested.0, requested.1, offered.0, offered.1)]
        SizeUnsupported {
            /// The device's path.
            device: String,
            /// The width and height asked.
            requested: (u32, u32),
            /// The width and height the device offered instead.
            offered: (u32, u32),
        },
        /// The device offers no format the SDK converts.
        #[error("{device} offers {offered}, which the SDK does not convert")]
        FormatUnsupported {
            /// The device's path.
            device: String,
            /// The fourcc the device offered.
            offered: String,
        },
        /// A request to the device failed.
        #[error("{call} on {device} failed: {source}")]
        Ioctl {
            /// The device's path.
            device: String,
            /// The request.
            call: &'static str,
            /// What the system said.
            #[source]
            source: io::Error,
        },
        /// The reading thread could not start.
        #[error("cannot start reading {device}: {source}")]
        Spawn {
            /// The device's path.
            device: String,
            /// What the system said.
            #[source]
            source: io::Error,
        },
    }

    /// How to open a V4L2 device, from [`v4l2`]; [`open`](Self::open) opens
    /// it.
    #[derive(Debug, Clone)]
    pub struct V4l2Config {
        device: PathBuf,
        width: u32,
        height: u32,
        buffers: u32,
        max_age_ms: u64,
    }

    /// The V4L2 capture device at `device` (`/dev/video0`), read at `width`
    /// x `height`, with [`DEFAULT_V4L2_BUFFERS`] buffers and frames stale
    /// past [`DEFAULT_PUSH_MAX_AGE_MS`]. Nothing is opened until
    /// [`V4l2Config::open`].
    ///
    /// ```no_run
    /// # use reactor_robot::{sources, Robot};
    /// # fn register(robot: &Robot) -> Result<(), sources::V4l2Error> {
    /// let scene = sources::v4l2("/dev/video0", 640, 480).open()?;
    /// robot.camera("scene", scene.reader());
    /// # Ok(())
    /// # }
    /// ```
    pub fn v4l2(device: impl AsRef<Path>, width: u32, height: u32) -> V4l2Config {
        V4l2Config {
            device: device.as_ref().to_path_buf(),
            width,
            height,
            buffers: DEFAULT_V4L2_BUFFERS,
            max_age_ms: DEFAULT_PUSH_MAX_AGE_MS,
        }
    }

    impl V4l2Config {
        /// Asks the device for `buffers` buffers, from 2 to 32; the device
        /// may give more or fewer. More buffers ride out a slow conversion,
        /// at no cost in latency: each capture takes the newest frame.
        pub fn buffers(mut self, buffers: u32) -> Self {
            self.buffers = buffers.clamp(2, 32);
            self
        }

        /// Frames older than `max_age_ms` when a capture reads them are
        /// stale, as with [`PushSource::max_age_ms`].
        pub fn max_age_ms(mut self, max_age_ms: u64) -> Self {
            self.max_age_ms = max_age_ms;
            self
        }

        /// Opens the device, sets its format and starts reading it.
        ///
        /// # Errors
        ///
        /// [`V4l2Error::Open`] for a device that cannot be opened,
        /// [`V4l2Error::NotCapture`] for one that does not capture video
        /// with streaming I/O, [`V4l2Error::SizeUnsupported`] and
        /// [`V4l2Error::FormatUnsupported`] when it takes no format the SDK
        /// converts at the size asked, [`V4l2Error::Ioctl`] when a request
        /// to it fails, and [`V4l2Error::Spawn`] when the reading thread
        /// cannot start. The device is closed again.
        pub fn open(self) -> Result<V4l2Source, V4l2Error> {
            let clock = Clock::new();
            let mut device = Device::open(&self.device, self.width, self.height, self.buffers)?;
            let format = device.format;
            let push = PushSource::new().max_age_ms(self.max_age_ms);
            let shared = Arc::new(Shared::default());
            let stop = Arc::new(AtomicBool::new(false));
            let name = self.device.display().to_string();
            let thread = {
                let push = push.clone();
                let shared = Arc::clone(&shared);
                let stop = Arc::clone(&stop);
                std::thread::Builder::new()
                    .name("reactor-v4l2".into())
                    .spawn(move || read_device(&mut device, &push, &shared, &stop, clock))
                    .map_err(|source| V4l2Error::Spawn {
                        device: name.clone(),
                        source,
                    })?
            };
            Ok(V4l2Source {
                push,
                shared,
                running: Arc::new(Running {
                    stop,
                    thread: Mutex::new(Some(thread)),
                }),
                device: name,
                format: format.pixel,
                width: format.width,
                height: format.height,
            })
        }
    }

    /// What a [`V4l2Source`] did so far.
    #[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
    pub struct V4l2Stats {
        /// Frames the device filled and the SDK dequeued.
        pub dequeued: u64,
        /// Frames dropped as damaged: marked so by the driver, or too short
        /// to convert.
        pub damaged: u64,
        /// What the converted frames went through, as a push source's.
        pub push: PushStats,
    }

    #[derive(Default)]
    struct Shared {
        dequeued: AtomicU64,
        damaged: AtomicU64,
        failure: Mutex<Option<String>>,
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

    /// A V4L2 device being read, whose newest frame each capture takes. See
    /// the [module](super).
    ///
    /// Cloning it gives another handle on the same device. The device is
    /// read until the last handle, and the last reader taken from one, is
    /// dropped.
    #[derive(Clone)]
    pub struct V4l2Source {
        push: PushSource,
        shared: Arc<Shared>,
        running: Arc<Running>,
        device: String,
        format: V4l2PixelFormat,
        width: u32,
        height: u32,
    }

    impl V4l2Source {
        /// The camera reader of this source, for [`Robot::camera`] or
        /// [`Readers::camera`]: each read takes the newest frame, as
        /// [`PushSource::take`]. It keeps the device read while it lives.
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

        /// The device's path.
        pub fn device(&self) -> &str {
            &self.device
        }

        /// The format the device sends, before conversion.
        pub fn format(&self) -> V4l2PixelFormat {
            self.format
        }

        /// The frames' width in pixels.
        pub fn width(&self) -> u32 {
            self.width
        }

        /// The frames' height in pixels.
        pub fn height(&self) -> u32 {
            self.height
        }

        /// What the source did so far.
        pub fn stats(&self) -> V4l2Stats {
            V4l2Stats {
                dequeued: self.shared.dequeued.load(Ordering::Relaxed),
                damaged: self.shared.damaged.load(Ordering::Relaxed),
                push: self.push.stats(),
            }
        }

        /// Why the device stopped being read, when it failed while
        /// streaming; `None` while it is read.
        pub fn failure(&self) -> Option<String> {
            self.shared
                .failure
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .clone()
        }
    }

    /// Reads `device` until `stop`, converting each frame and pushing it.
    fn read_device(
        device: &mut Device,
        push: &PushSource,
        shared: &Shared,
        stop: &AtomicBool,
        clock: Clock,
    ) {
        let format = device.format;
        let bytes_per_line = format.bytes_per_line as usize;
        while !stop.load(Ordering::Relaxed) {
            let ready = device.wait(POLL_MS).map_err(|e| e.to_string());
            let result = match ready {
                Ok(false) => continue,
                Ok(true) => device
                    .next(|bytes, meta| {
                        shared.dequeued.fetch_add(1, Ordering::Relaxed);
                        let Some(rgb) = convert(format, bytes_per_line, bytes, &meta) else {
                            shared.damaged.fetch_add(1, Ordering::Relaxed);
                            return;
                        };
                        let stamp = stamp_us(&clock, meta.monotonic_ns);
                        // Handed over, not copied again. A refused frame is
                        // counted in the push stats.
                        let _ = push.push_owned(
                            format.width,
                            format.height,
                            PixelFormat::Rgb8,
                            rgb,
                            stamp,
                        );
                    })
                    .map(|_| ())
                    .map_err(|e| e.to_string()),
                Err(e) => Err(e),
            };
            if let Err(failure) = result {
                log::warn!("v4l2 source stopped: {failure}");
                *shared
                    .failure
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(failure);
                return;
            }
        }
    }

    fn convert(
        format: super::device::Negotiated,
        bytes_per_line: usize,
        bytes: &[u8],
        meta: &Meta,
    ) -> Option<Vec<u8>> {
        if meta.error {
            return None;
        }
        let mut rgb = Vec::new();
        convert_to_rgb8(
            format.pixel,
            format.width,
            format.height,
            bytes_per_line,
            bytes,
            &mut rgb,
        )
        .ok()?;
        Some(rgb)
    }

    /// The frame's stamp on the robot's clock: its monotonic stamp kept by
    /// its age, or now when the driver gave none.
    fn stamp_us(clock: &Clock, monotonic_ns: Option<i128>) -> i64 {
        let robot_now_us = clock.now_us();
        match monotonic_ns {
            Some(stamp_ns) => by_age(robot_now_us, sys::monotonic_now_ns(), stamp_ns),
            None => robot_now_us,
        }
    }

    /// `stamp_ns` on a clock that reads `now_ns`, moved to a clock that reads
    /// `robot_now_us`, keeping its age; never later than `robot_now_us`.
    fn by_age(robot_now_us: i64, now_ns: i128, stamp_ns: i128) -> i64 {
        let age_us = ((now_ns - stamp_ns) / 1_000).max(0);
        let age_us = i64::try_from(age_us).unwrap_or(i64::MAX);
        robot_now_us.saturating_sub(age_us)
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn by_age_keeps_the_age_of_the_stamp() {
            assert_eq!(by_age(50_000, 9_000_000_000, 8_992_000_000), 42_000);
        }

        #[test]
        fn by_age_never_converts_past_now() {
            assert_eq!(by_age(50_000, 9_000_000_000, 9_500_000_000), 50_000);
        }

        #[test]
        fn opening_a_missing_device_fails_with_its_path() {
            let error = v4l2("/dev/no-such-video-device", 640, 480)
                .open()
                .err()
                .expect("no such device");
            assert!(
                matches!(error, V4l2Error::Open { ref device, .. } if device == "/dev/no-such-video-device")
            );
        }

        #[test]
        fn opening_a_file_that_is_not_a_device_fails() {
            let error = v4l2("/dev/null", 640, 480)
                .open()
                .err()
                .expect("not a camera");
            assert!(matches!(
                error,
                V4l2Error::Ioctl {
                    call: "VIDIOC_QUERYCAP",
                    ..
                }
            ));
        }
    }
}
