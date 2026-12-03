//! The bridge's cameras: images read from ROS 2 topics, stamped from their
//! headers, and grouped into the captures the robot sends.
//!
//! Each camera listed in the configuration is a topic of
//! `sensor_msgs/msg/Image` or `sensor_msgs/msg/CompressedImage`, subscribed
//! untyped, with the message as JSON, under the sensor-data QoS (best effort,
//! a shallow queue): a camera's frames are worth only while they are new, so
//! a late one is better lost than waited for.
//!
//! * **Stamped from the header.** A frame's stamp is its `header.stamp`, the
//!   instant its driver says it was exposed, converted to the robot's clock
//!   as soon as the message arrives ([`Clock::from_ros_time`]), before the
//!   image is decoded. It is never the instant the bridge received it.
//! * **RGB8.** Raw images in `rgb8`, `bgr8`, `mono8` and `yuv422` (and
//!   `yuv422_yuy2`) are converted to RGB8, rows padded to `step` or not; a
//!   compressed image is decoded from JPEG or PNG. Any other encoding, and a
//!   message that does not hold the image it describes, is refused, logged
//!   and counted in [`CameraStats::refused`].
//! * **Forward only.** A frame whose stamp is not newer than the newest of
//!   its camera is refused, counted in [`CameraStats::not_newer`]: the model
//!   drops a stamp that goes back, and a capture never sends a frame twice.
//! * **Grouped by the nearest stamp.** One camera is the reference: the
//!   `capture.trigger` camera, or else the first one listed. A capture takes
//!   the reference's newest frame, once, and its stamp is the capture's
//!   stamp; every other camera gives the frame, among its recent ones it did
//!   not send yet, whose `header.stamp` is nearest to it. Each frame keeps
//!   its own stamp ([`Capture::frame_at`]), so the model sees how far apart
//!   they really are. A camera with no frame left to send is left out of
//!   that capture.
//! * **At a rate or on a trigger.** With `capture.hz`, or the model's rate,
//!   a capture is due at each tick, drift-free; a tick whose reference has
//!   no new frame sends nothing, counted in [`LoopStats::idle_ticks`]. With
//!   `capture.trigger`, each frame of that camera starts a capture as it
//!   arrives; the other cameras give what has arrived by then.
//!
//! r2r hands an untyped message over as JSON, with `uint8[]` fields as arrays
//! of numbers: what the bridge reads here, and what its tests replay.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use reactor_robot::{CameraFrame, Capture, Clock, Image};
use serde_json::Value;

use crate::config::{CameraEntry, CaptureSection, ImageType};

/// The ROS 2 type of a raw image topic.
pub const IMAGE_TYPE: &str = "sensor_msgs/msg/Image";

/// The ROS 2 type of a compressed image topic.
pub const COMPRESSED_IMAGE_TYPE: &str = "sensor_msgs/msg/CompressedImage";

/// The recent frames each camera keeps to pick the nearest from: about a
/// quarter of a second of a 30 Hz camera. An older frame is dropped as a new
/// one arrives.
pub const RING_FRAMES: usize = 8;

/// How long a capture loop waits at most before it looks at whether it was
/// stopped, which bounds how long [`CaptureLoop::stop`] takes.
const STOP_POLL: Duration = Duration::from_millis(50);

/// The ROS 2 message type of a topic of `kind`.
pub fn ros_type(kind: ImageType) -> &'static str {
    match kind {
        ImageType::Image => IMAGE_TYPE,
        ImageType::CompressedImage => COMPRESSED_IMAGE_TYPE,
    }
}

/// A ROS time, `builtin_interfaces/msg/Time`: as a `header.stamp` holds it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RosTime {
    /// Whole seconds.
    pub sec: i32,
    /// Nanoseconds past `sec`, below a billion.
    pub nanosec: u32,
}

/// Why an image message was not read.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum DecodeError {
    /// A field is missing, or not of its type.
    #[error("{0} is missing or not of its type")]
    Field(&'static str),
    /// The raw image's encoding is not one the bridge converts.
    #[error("encoding {0:?} is not one of rgb8, bgr8, mono8, yuv422 and yuv422_yuy2")]
    Encoding(String),
    /// The image has no pixels.
    #[error("the image is empty ({width}x{height})")]
    Empty {
        /// Width in pixels.
        width: u32,
        /// Height in pixels.
        height: u32,
    },
    /// A row is shorter than the pixels of its width.
    #[error("a {width}-pixel row of {encoding} needs {needed} bytes; step is {step}")]
    Step {
        /// The image's encoding.
        encoding: String,
        /// Width in pixels.
        width: u32,
        /// The bytes a row needs.
        needed: usize,
        /// The bytes a row has.
        step: usize,
    },
    /// `data` does not hold `height` rows of `step` bytes.
    #[error("data has {actual} bytes; {height} rows of {step} need {expected}")]
    Data {
        /// Height in pixels.
        height: u32,
        /// The bytes of a row.
        step: usize,
        /// The bytes the rows need.
        expected: usize,
        /// The bytes `data` holds.
        actual: usize,
    },
    /// A `yuv422` image shares chroma between pixel pairs, so its width is
    /// even.
    #[error("a yuv422 image has an even width, not {0}")]
    OddWidth(u32),
    /// The compressed image is not a JPEG or PNG that decodes.
    #[error("could not decode the {format:?} image: {message}")]
    Compressed {
        /// The message's `format`.
        format: String,
        /// What decoding it failed with.
        message: String,
    },
}

/// Why a camera's message did not become a frame.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum FrameRefused {
    /// The message is not an image the bridge reads.
    #[error("{0}")]
    Decode(#[from] DecodeError),
    /// The stamp converts to before the robot clock's epoch: the frame is
    /// older than the bridge.
    #[error("header.stamp converts to {capture_time_us} us, before the robot's clock started")]
    BeforeClock {
        /// The converted stamp.
        capture_time_us: i64,
    },
    /// The stamp is not newer than the newest of the camera.
    #[error("header.stamp converts to {capture_time_us} us, not newer than {newest_us} us")]
    NotNewer {
        /// The converted stamp.
        capture_time_us: i64,
        /// The newest stamp of the camera.
        newest_us: i64,
    },
}

/// The `header.stamp` of a message.
///
/// # Errors
///
/// [`DecodeError::Field`] when the message has no `header.stamp` with an
/// `i32` `sec` and a `nanosec` below a billion.
pub fn header_stamp(message: &Value) -> Result<RosTime, DecodeError> {
    let stamp = &message["header"]["stamp"];
    let sec = stamp["sec"]
        .as_i64()
        .and_then(|s| i32::try_from(s).ok())
        .ok_or(DecodeError::Field("header.stamp.sec"))?;
    let nanosec = stamp["nanosec"]
        .as_u64()
        .and_then(|n| u32::try_from(n).ok())
        .filter(|n| *n < 1_000_000_000)
        .ok_or(DecodeError::Field("header.stamp.nanosec"))?;
    Ok(RosTime { sec, nanosec })
}

/// The image of a message of `kind`, as an RGB8 frame with no stamp.
///
/// # Errors
///
/// The [`DecodeError`] that says what in the message is not an image the
/// bridge reads.
pub fn decode(kind: ImageType, message: &Value) -> Result<CameraFrame, DecodeError> {
    match kind {
        ImageType::Image => decode_raw(message),
        ImageType::CompressedImage => decode_compressed(message),
    }
}

fn decode_raw(message: &Value) -> Result<CameraFrame, DecodeError> {
    let dimension = |field: &'static str| {
        message[field]
            .as_u64()
            .and_then(|v| u32::try_from(v).ok())
            .ok_or(DecodeError::Field(field))
    };
    let (width, height) = (dimension("width")?, dimension("height")?);
    let step = dimension("step")? as usize;
    let encoding = message["encoding"]
        .as_str()
        .ok_or(DecodeError::Field("encoding"))?;
    let layout = match encoding {
        "rgb8" => RawLayout::Rgb,
        "bgr8" => RawLayout::Bgr,
        "mono8" => RawLayout::Mono,
        "yuv422" => RawLayout::Uyvy,
        "yuv422_yuy2" => RawLayout::Yuyv,
        other => return Err(DecodeError::Encoding(other.to_owned())),
    };
    if width == 0 || height == 0 {
        return Err(DecodeError::Empty { width, height });
    }
    if matches!(layout, RawLayout::Uyvy | RawLayout::Yuyv) && width % 2 != 0 {
        return Err(DecodeError::OddWidth(width));
    }
    let needed = width as usize * layout.bytes_per_pixel();
    if step < needed {
        return Err(DecodeError::Step {
            encoding: encoding.to_owned(),
            width,
            needed,
            step,
        });
    }
    let data = bytes(&message["data"])?;
    let expected = step * height as usize;
    if data.len() != expected {
        return Err(DecodeError::Data {
            height,
            step,
            expected,
            actual: data.len(),
        });
    }
    let mut rgb = Vec::with_capacity(width as usize * height as usize * 3);
    for row in data.chunks_exact(step) {
        layout.to_rgb(&row[..needed], &mut rgb);
    }
    Ok(CameraFrame::rgb8(width, height, rgb))
}

fn decode_compressed(message: &Value) -> Result<CameraFrame, DecodeError> {
    let format = message["format"]
        .as_str()
        .ok_or(DecodeError::Field("format"))?;
    let data = bytes(&message["data"])?;
    let image = image::load_from_memory(&data).map_err(|error| DecodeError::Compressed {
        format: format.to_owned(),
        message: error.to_string(),
    })?;
    let rgb = image.into_rgb8();
    let (width, height) = rgb.dimensions();
    if width == 0 || height == 0 {
        return Err(DecodeError::Empty { width, height });
    }
    Ok(CameraFrame::rgb8(width, height, rgb.into_raw()))
}

/// A `uint8[]` field, as r2r gives it: an array of numbers below 256.
fn bytes(field: &Value) -> Result<Vec<u8>, DecodeError> {
    field
        .as_array()
        .and_then(|values| {
            values
                .iter()
                .map(|v| v.as_u64().and_then(|b| u8::try_from(b).ok()))
                .collect::<Option<Vec<u8>>>()
        })
        .ok_or(DecodeError::Field("data"))
}

/// How a raw image row lays out its pixels.
#[derive(Debug, Clone, Copy)]
enum RawLayout {
    Rgb,
    Bgr,
    Mono,
    /// `yuv422` in ROS: U, Y0, V, Y1 for each pair of pixels.
    Uyvy,
    /// `yuv422_yuy2`: Y0, U, Y1, V for each pair of pixels.
    Yuyv,
}

impl RawLayout {
    fn bytes_per_pixel(self) -> usize {
        match self {
            RawLayout::Rgb | RawLayout::Bgr => 3,
            RawLayout::Mono => 1,
            RawLayout::Uyvy | RawLayout::Yuyv => 2,
        }
    }

    /// Appends the pixels of `row`, without its padding, to `rgb`.
    fn to_rgb(self, row: &[u8], rgb: &mut Vec<u8>) {
        match self {
            RawLayout::Rgb => rgb.extend_from_slice(row),
            RawLayout::Bgr => {
                for px in row.chunks_exact(3) {
                    rgb.extend_from_slice(&[px[2], px[1], px[0]]);
                }
            }
            RawLayout::Mono => {
                for &y in row {
                    rgb.extend_from_slice(&[y, y, y]);
                }
            }
            RawLayout::Uyvy => {
                for pair in row.chunks_exact(4) {
                    let (u, y0, v, y1) = (pair[0], pair[1], pair[2], pair[3]);
                    rgb.extend_from_slice(&yuv_to_rgb(y0, u, v));
                    rgb.extend_from_slice(&yuv_to_rgb(y1, u, v));
                }
            }
            RawLayout::Yuyv => {
                for pair in row.chunks_exact(4) {
                    let (y0, u, y1, v) = (pair[0], pair[1], pair[2], pair[3]);
                    rgb.extend_from_slice(&yuv_to_rgb(y0, u, v));
                    rgb.extend_from_slice(&yuv_to_rgb(y1, u, v));
                }
            }
        }
    }
}

/// One pixel of BT.601 limited-range YUV, as cameras send it, in RGB.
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

/// What a camera did so far.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct CameraStats {
    /// Frames kept, to be sent.
    pub received: u64,
    /// Messages that were not an image the bridge reads, or whose stamp
    /// converts to before the robot's clock started.
    pub refused: u64,
    /// Frames whose stamp was not newer than the newest of the camera.
    pub not_newer: u64,
    /// Frames a capture sent.
    pub sent: u64,
}

/// One camera's recent frames, oldest first, each with its stamp set.
#[derive(Default)]
struct Track {
    ring: VecDeque<CameraFrame>,
    newest_us: Option<i64>,
    /// The stamp of the last frame a capture took from this camera.
    sent_us: Option<i64>,
    stats: CameraStats,
    /// The last refusal logged, so a camera that keeps sending one kind of
    /// bad message logs it once.
    last_refusal: Option<String>,
}

fn stamp(frame: &CameraFrame) -> i64 {
    frame.capture_time_us.unwrap_or_default()
}

impl Track {
    fn push(&mut self, frame: CameraFrame) -> Result<(), FrameRefused> {
        let capture_time_us = stamp(&frame);
        if let Some(newest_us) = self.newest_us.filter(|n| capture_time_us <= *n) {
            self.stats.not_newer += 1;
            return Err(FrameRefused::NotNewer {
                capture_time_us,
                newest_us,
            });
        }
        self.ring.push_back(frame);
        if self.ring.len() > RING_FRAMES {
            self.ring.pop_front();
        }
        self.newest_us = Some(capture_time_us);
        self.stats.received += 1;
        Ok(())
    }

    /// The newest frame not sent yet.
    fn newest_unsent(&self) -> Option<i64> {
        self.ring
            .back()
            .map(stamp)
            .filter(|s| self.sent_us.is_none_or(|sent| *s > sent))
    }

    /// Takes the frame not sent yet whose stamp is nearest `reference_us`,
    /// the newer of two as near, and drops the frames before it.
    fn take_nearest(&mut self, reference_us: i64) -> Option<CameraFrame> {
        let sent_us = self.sent_us;
        let index = self
            .ring
            .iter()
            .enumerate()
            .filter(|(_, f)| sent_us.is_none_or(|sent| stamp(f) > sent))
            .min_by_key(|(i, f)| ((stamp(f) - reference_us).unsigned_abs(), usize::MAX - i))
            .map(|(i, _)| i)?;
        let frame = self.ring.drain(..=index).next_back()?;
        self.sent_us = frame.capture_time_us;
        self.stats.sent += 1;
        Some(frame)
    }
}

/// The frames of every camera, and the grouping of a capture from them.
struct Grouper {
    names: Vec<String>,
    tracks: Vec<Track>,
    reference: usize,
}

impl Grouper {
    /// The capture of the reference camera's newest frame not sent yet, and
    /// of the frame of every other camera nearest it; `None` when the
    /// reference has no such frame.
    fn group(&mut self) -> Option<Capture> {
        let reference_us = self.tracks[self.reference].newest_unsent()?;
        let mut capture = Capture::at(reference_us)?;
        for (name, track) in self.names.iter().zip(&mut self.tracks) {
            let Some(frame) = track.take_nearest(reference_us) else {
                continue;
            };
            let image = Image {
                width: frame.width,
                height: frame.height,
                format: frame.format,
                data: &frame.data,
            };
            // Each frame was checked as it was decoded, and its stamp as it
            // was kept, so the capture takes it.
            if let Err(error) = capture.frame_at(name, image, stamp(&frame)) {
                log::warn!("camera {name:?}: frame left out of the capture: {error}");
            }
        }
        Some(capture)
    }
}

/// Converts a `header.stamp` to microseconds on the robot's clock.
pub type StampConverter = Box<dyn Fn(RosTime) -> i64 + Send + Sync>;

/// The bridge's cameras: the frames their topics deliver, and the captures
/// grouped from them. Shared by the node's subscriptions, which
/// [`receive`](Self::receive) messages, and the [`CaptureLoop`], which takes
/// captures.
pub struct CameraHub {
    kinds: Vec<ImageType>,
    grouper: Mutex<Grouper>,
    /// Notified when the reference camera keeps a frame.
    fresh: Condvar,
    convert: StampConverter,
}

impl CameraHub {
    /// The cameras listed, whose stamps convert to `clock` by their age on
    /// the wall clock ([`Clock::from_ros_time`]), with the camera at index
    /// `reference` as the reference of each capture.
    ///
    /// # Panics
    ///
    /// When `reference` is not the index of one of `cameras`.
    pub fn new(cameras: &[CameraEntry], reference: usize, clock: Clock) -> Self {
        Self::with_converter(
            cameras,
            reference,
            Box::new(move |t: RosTime| clock.from_ros_time(t.sec, t.nanosec)),
        )
    }

    /// The cameras listed, whose stamps convert with `convert`. See
    /// [`new`](Self::new).
    ///
    /// # Panics
    ///
    /// When `reference` is not the index of one of `cameras`.
    pub fn with_converter(
        cameras: &[CameraEntry],
        reference: usize,
        convert: StampConverter,
    ) -> Self {
        assert!(reference < cameras.len(), "no camera at index {reference}");
        Self {
            kinds: cameras.iter().map(|c| c.kind).collect(),
            grouper: Mutex::new(Grouper {
                names: cameras.iter().map(|c| c.name.clone()).collect(),
                tracks: cameras.iter().map(|_| Track::default()).collect(),
                reference,
            }),
            fresh: Condvar::new(),
            convert,
        }
    }

    /// Keeps the image of `message`, which the topic of the camera at index
    /// `camera` delivered, stamped with its `header.stamp` converted to the
    /// robot's clock. Returns that stamp.
    ///
    /// The stamp is converted first, before the image is decoded, so how
    /// long decoding takes does not age it. A refused message is logged,
    /// once for as long as the camera keeps sending the same refusal, and
    /// counted in [`CameraStats`].
    ///
    /// # Errors
    ///
    /// The [`FrameRefused`] that says why the message is not kept.
    ///
    /// # Panics
    ///
    /// When `camera` is not the index of one of the cameras.
    pub fn receive(&self, camera: usize, message: &Value) -> Result<i64, FrameRefused> {
        let result = self.read(camera, message).and_then(|frame| {
            let capture_time_us = stamp(&frame);
            let mut grouper = self.lock();
            grouper.tracks[camera].push(frame)?;
            if camera == grouper.reference {
                self.fresh.notify_all();
            }
            Ok(capture_time_us)
        });
        let mut grouper = self.lock();
        let name = grouper.names[camera].clone();
        let track = &mut grouper.tracks[camera];
        match &result {
            Ok(_) => track.last_refusal = None,
            Err(refused) => {
                if !matches!(refused, FrameRefused::NotNewer { .. }) {
                    track.stats.refused += 1;
                }
                let message = refused.to_string();
                if track.last_refusal.as_deref() != Some(message.as_str()) {
                    log::warn!("camera {name:?}: message refused: {message}");
                    track.last_refusal = Some(message);
                }
            }
        }
        result
    }

    fn read(&self, camera: usize, message: &Value) -> Result<CameraFrame, FrameRefused> {
        let capture_time_us = (self.convert)(header_stamp(message)?);
        if capture_time_us < 0 {
            return Err(FrameRefused::BeforeClock { capture_time_us });
        }
        Ok(decode(self.kinds[camera], message)?.at(capture_time_us))
    }

    /// The next capture, now: the reference camera's newest frame not sent
    /// yet, and the nearest frame of every other camera; `None` when the
    /// reference has no new frame. See the [module](self).
    pub fn take_capture(&self) -> Option<Capture> {
        self.lock().group()
    }

    /// The next capture, as soon as the reference camera keeps a new frame,
    /// or `None` after `timeout` without one.
    pub fn wait_capture(&self, timeout: Duration) -> Option<Capture> {
        let deadline = Instant::now() + timeout;
        let mut grouper = self.lock();
        loop {
            if let Some(capture) = grouper.group() {
                return Some(capture);
            }
            let left = deadline.checked_duration_since(Instant::now())?;
            grouper = self
                .fresh
                .wait_timeout(grouper, left)
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .0;
        }
    }

    /// What each camera did so far, by name, in the order listed.
    pub fn stats(&self) -> Vec<(String, CameraStats)> {
        let grouper = self.lock();
        grouper
            .names
            .iter()
            .cloned()
            .zip(grouper.tracks.iter().map(|t| t.stats))
            .collect()
    }

    /// The hub's lock, which no code under it can panic while holding; taken
    /// all the same if one did.
    fn lock(&self) -> MutexGuard<'_, Grouper> {
        self.grouper
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

/// When a [`CaptureLoop`] sends a capture.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Schedule {
    /// At this many ticks a second, drift-free: tick `n` is due at
    /// `start + n / hz`, and ticks a slow send made the loop miss are
    /// skipped rather than sent late.
    Hz(f64),
    /// As each frame of the reference camera arrives.
    Trigger,
}

/// When captures are sent, and which camera, by index, is their reference,
/// for the `capture` section and the cameras listed, given the rate the
/// model states.
///
/// # Errors
///
/// A message when there is neither `capture.hz` nor `capture.trigger`, and
/// the model states no rate; or when the trigger is not a camera listed.
pub fn schedule(
    capture: &CaptureSection,
    cameras: &[CameraEntry],
    model_hz: Option<f64>,
) -> Result<(Schedule, usize), String> {
    if let Some(trigger) = &capture.trigger {
        let index = cameras
            .iter()
            .position(|c| &c.name == trigger)
            .ok_or_else(|| format!("capture.trigger {trigger:?} is not a camera listed"))?;
        return Ok((Schedule::Trigger, index));
    }
    match capture.hz.or(model_hz) {
        Some(hz) if hz.is_finite() && hz > 0.0 => Ok((Schedule::Hz(hz), 0)),
        Some(hz) => Err(format!("the capture rate {hz} is not above zero")),
        None => {
            Err("the model states no rate: set capture.hz, or capture.trigger to a camera".into())
        }
    }
}

/// What a [`CaptureLoop`] did so far.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct LoopStats {
    /// Captures handed to the robot.
    pub captures: u64,
    /// Ticks whose reference camera had no new frame, which sent nothing.
    pub idle_ticks: u64,
    /// Ticks skipped because the loop fell a whole period behind.
    pub missed_ticks: u64,
    /// Captures the robot refused to send, as it does while not connected.
    pub send_errors: u64,
}

/// The thread that takes captures from a [`CameraHub`] on its
/// [`Schedule`] and sends them. Stopped by [`stop`](Self::stop), or when
/// dropped.
pub struct CaptureLoop {
    stop: Arc<AtomicBool>,
    stats: Arc<Mutex<LoopStats>>,
    thread: Option<JoinHandle<()>>,
}

impl CaptureLoop {
    /// Starts the loop: on `schedule`, each capture `hub` gives goes to
    /// `send`, whose error is logged, at debug, and counted in
    /// [`LoopStats::send_errors`]; the loop goes on.
    pub fn start(
        hub: Arc<CameraHub>,
        schedule: Schedule,
        mut send: impl FnMut(Capture) -> Result<(), String> + Send + 'static,
    ) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let stats = Arc::new(Mutex::new(LoopStats::default()));
        let (thread_stop, thread_stats) = (Arc::clone(&stop), Arc::clone(&stats));
        let thread = thread::Builder::new()
            .name("reactor-ros2-capture".into())
            .spawn(move || {
                let count = |f: &dyn Fn(&mut LoopStats)| {
                    f(&mut thread_stats
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner()))
                };
                let mut deliver = |capture: Capture| match send(capture) {
                    Ok(()) => count(&|s| s.captures += 1),
                    Err(error) => {
                        log::debug!("capture not sent: {error}");
                        count(&|s| s.send_errors += 1);
                    }
                };
                match schedule {
                    Schedule::Trigger => {
                        while !thread_stop.load(Ordering::Relaxed) {
                            if let Some(capture) = hub.wait_capture(STOP_POLL) {
                                deliver(capture);
                            }
                        }
                    }
                    Schedule::Hz(hz) => {
                        let period = Duration::from_secs_f64(1.0 / hz);
                        let start = Instant::now();
                        let mut tick: u32 = 0;
                        while !thread_stop.load(Ordering::Relaxed) {
                            let due = start + period * tick;
                            let now = Instant::now();
                            if now < due {
                                thread::sleep((due - now).min(STOP_POLL));
                                continue;
                            }
                            match hub.take_capture() {
                                Some(capture) => deliver(capture),
                                None => count(&|s| s.idle_ticks += 1),
                            }
                            // The last tick already due; a whole period or
                            // more past the next one skips to the grid.
                            let elapsed = Instant::now().duration_since(start);
                            let due_tick = (elapsed.as_secs_f64() / period.as_secs_f64()) as u32;
                            if due_tick >= tick + 2 {
                                count(&|s| s.missed_ticks += u64::from(due_tick - tick));
                                tick = due_tick + 1;
                            } else {
                                tick += 1;
                            }
                        }
                    }
                }
            })
            .expect("could not start the capture thread");
        Self {
            stop,
            stats,
            thread: Some(thread),
        }
    }

    /// What the loop did so far.
    pub fn stats(&self) -> LoopStats {
        *self
            .stats
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Stops the loop, within [`STOP_POLL`] of the call or the send in
    /// flight, and waits for its thread. Returns what it did.
    pub fn stop(mut self) -> LoopStats {
        self.halt();
        self.stats()
    }

    fn halt(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

impl Drop for CaptureLoop {
    fn drop(&mut self) {
        self.halt();
    }
}

#[cfg(test)]
mod tests {
    use std::sync::mpsc;
    use std::time::{SystemTime, UNIX_EPOCH};

    use reactor_robot::CapturedFrame;
    use serde_json::json;

    use super::*;

    /// The ROS time every recorded message is stamped near.
    const T0_SEC: i32 = 1_767_225_600;

    /// Messages as r2r delivers them from an untyped subscription, recorded
    /// to JSON: one per encoding the bridge reads, of a small image.
    fn recorded(name: &str) -> Value {
        let text = match name {
            "rgb8" => include_str!("../testdata/image_rgb8.json"),
            "bgr8" => include_str!("../testdata/image_bgr8.json"),
            "mono8" => include_str!("../testdata/image_mono8.json"),
            "yuv422" => include_str!("../testdata/image_yuv422.json"),
            "yuv422_yuy2" => include_str!("../testdata/image_yuv422_yuy2.json"),
            "png" => include_str!("../testdata/compressed_png.json"),
            "jpeg" => include_str!("../testdata/compressed_jpeg.json"),
            other => panic!("no recording {other}"),
        };
        serde_json::from_str(text).unwrap()
    }

    /// The 4x2 image every raw recording holds, in RGB8: red, green, blue,
    /// white; then black, gray, yellow, cyan.
    const PIXELS: [[u8; 3]; 8] = [
        [255, 0, 0],
        [0, 255, 0],
        [0, 0, 255],
        [255, 255, 255],
        [0, 0, 0],
        [128, 128, 128],
        [255, 255, 0],
        [0, 255, 255],
    ];

    /// The 4x2 image the YUV recordings hold, in RGB8: the two pixels of
    /// each pair share their chroma, so each pair is of one color: red,
    /// blue; then gray, yellow.
    const YUV_PIXELS: [[u8; 3]; 8] = [
        [255, 0, 0],
        [255, 0, 0],
        [0, 0, 255],
        [0, 0, 255],
        [128, 128, 128],
        [128, 128, 128],
        [255, 255, 0],
        [255, 255, 0],
    ];

    fn rgb(pixels: &[[u8; 3]]) -> Vec<u8> {
        pixels.iter().flatten().copied().collect()
    }

    /// A message of camera `name` with its stamp moved to `offset_us`
    /// microseconds past [`T0_SEC`].
    fn stamped(name: &str, offset_us: i64) -> Value {
        let mut message = recorded(name);
        let ns = i64::from(T0_SEC) * 1_000_000_000 + offset_us * 1_000;
        message["header"]["stamp"] = json!({
            "sec": ns.div_euclid(1_000_000_000),
            "nanosec": ns.rem_euclid(1_000_000_000),
        });
        message
    }

    /// Converts a ROS time to microseconds past [`T0_SEC`], so the stamps of
    /// a test do not depend on when it runs.
    fn since_t0() -> StampConverter {
        Box::new(|t: RosTime| {
            (i64::from(t.sec) - i64::from(T0_SEC)) * 1_000_000 + i64::from(t.nanosec) / 1_000
        })
    }

    fn entry(name: &str, kind: ImageType) -> CameraEntry {
        CameraEntry {
            name: name.into(),
            topic: format!("/{name}/image"),
            kind,
        }
    }

    /// A hub of a raw `scene` camera, the reference, and a raw `wrist`.
    fn two_cameras() -> CameraHub {
        CameraHub::with_converter(
            &[
                entry("scene", ImageType::Image),
                entry("wrist", ImageType::Image),
            ],
            0,
            since_t0(),
        )
    }

    fn stamps(capture: &Capture) -> Vec<(&str, i64)> {
        capture
            .frames()
            .iter()
            .map(|f: &CapturedFrame| (f.track.as_str(), f.capture_time_us))
            .collect()
    }

    #[test]
    fn raw_images_of_every_encoding_are_read_as_rgb8() {
        for name in ["rgb8", "bgr8", "mono8"] {
            let frame = decode(ImageType::Image, &recorded(name)).unwrap();
            assert_eq!((frame.width, frame.height), (4, 2), "{name}");
            let expected: Vec<[u8; 3]> = if name == "mono8" {
                PIXELS
                    .iter()
                    .map(|p| {
                        let y = p[0];
                        [y, y, y]
                    })
                    .collect()
            } else {
                PIXELS.to_vec()
            };
            assert_eq!(frame.data, rgb(&expected), "{name}");
            assert_eq!(frame.capture_time_us, None, "decoding does not stamp");
        }
    }

    #[test]
    fn a_padded_row_is_read_without_its_padding() {
        let message = recorded("rgb8");
        assert_eq!(message["step"], 16, "the recording pads its 12-byte rows");
        let frame = decode(ImageType::Image, &message).unwrap();
        assert_eq!(frame.data.len(), 4 * 2 * 3);
    }

    #[test]
    fn yuv422_is_converted_in_either_byte_order() {
        for name in ["yuv422", "yuv422_yuy2"] {
            let frame = decode(ImageType::Image, &recorded(name)).unwrap();
            assert_eq!((frame.width, frame.height), (4, 2), "{name}");
            for (got, want) in frame.data.chunks(3).zip(YUV_PIXELS.iter()) {
                for (g, w) in got.iter().zip(want) {
                    assert!(g.abs_diff(*w) <= 3, "{name}: {got:?} is not near {want:?}");
                }
            }
        }
        // Gray converts exactly, whatever the chroma rounding.
        assert_eq!(yuv_to_rgb(235, 128, 128), [255, 255, 255]);
        assert_eq!(yuv_to_rgb(16, 128, 128), [0, 0, 0]);
    }

    #[test]
    fn compressed_images_are_decoded_from_png_and_jpeg() {
        let png = decode(ImageType::CompressedImage, &recorded("png")).unwrap();
        assert_eq!((png.width, png.height), (4, 2));
        assert_eq!(png.data, rgb(&PIXELS), "PNG is lossless");

        let jpeg = decode(ImageType::CompressedImage, &recorded("jpeg")).unwrap();
        assert_eq!((jpeg.width, jpeg.height), (16, 16));
        for px in jpeg.data.chunks(3) {
            for (g, w) in px.iter().zip([200u8, 100, 50]) {
                assert!(g.abs_diff(w) <= 8, "{px:?} is not near the flat color");
            }
        }
    }

    #[test]
    fn a_message_that_is_not_an_image_the_bridge_reads_is_refused() {
        let image = |edit: &dyn Fn(&mut Value)| {
            let mut message = recorded("rgb8");
            edit(&mut message);
            decode(ImageType::Image, &message).unwrap_err()
        };
        assert_eq!(
            image(&|m| m["encoding"] = json!("rgba8")),
            DecodeError::Encoding("rgba8".into())
        );
        assert_eq!(
            image(&|m| m["encoding"] = json!("16UC1")),
            DecodeError::Encoding("16UC1".into())
        );
        assert!(matches!(
            image(&|m| m["step"] = json!(8)),
            DecodeError::Step {
                needed: 12,
                step: 8,
                ..
            }
        ));
        assert!(matches!(
            image(&|m| m["data"].as_array_mut().unwrap().truncate(20)),
            DecodeError::Data {
                expected: 32,
                actual: 20,
                ..
            }
        ));
        assert_eq!(
            image(&|m| m["data"][0] = json!(256)),
            DecodeError::Field("data")
        );
        assert_eq!(
            image(&|m| m["width"] = json!(0)),
            DecodeError::Empty {
                width: 0,
                height: 2
            }
        );
        assert_eq!(
            image(&|m| {
                m.as_object_mut().unwrap().remove("encoding");
            }),
            DecodeError::Field("encoding")
        );

        let mut odd = recorded("yuv422");
        odd["width"] = json!(3);
        assert_eq!(
            decode(ImageType::Image, &odd).unwrap_err(),
            DecodeError::OddWidth(3)
        );

        let mut garbage = recorded("jpeg");
        garbage["data"] = json!([1, 2, 3, 4]);
        assert!(matches!(
            decode(ImageType::CompressedImage, &garbage).unwrap_err(),
            DecodeError::Compressed { .. }
        ));
    }

    #[test]
    fn the_stamp_is_read_from_the_header() {
        assert_eq!(
            header_stamp(&recorded("rgb8")).unwrap(),
            RosTime {
                sec: T0_SEC,
                nanosec: 33_000_000
            }
        );
        let mut message = recorded("rgb8");
        message["header"]["stamp"]["nanosec"] = json!(1_000_000_000u64);
        assert_eq!(
            header_stamp(&message).unwrap_err(),
            DecodeError::Field("header.stamp.nanosec")
        );
        message["header"] = json!({"frame_id": "camera"});
        assert_eq!(
            header_stamp(&message).unwrap_err(),
            DecodeError::Field("header.stamp.sec")
        );
    }

    #[test]
    fn a_frame_is_stamped_from_its_header_converted_to_the_robot_clock() {
        let clock = Clock::new();
        let hub = CameraHub::new(&[entry("scene", ImageType::Image)], 0, clock);
        // Long enough after the clock's epoch that the stamp is after it.
        thread::sleep(Duration::from_millis(30));
        // A message exposed 20 ms ago, by the wall clock ROS time follows.
        let exposed =
            SystemTime::now().duration_since(UNIX_EPOCH).unwrap() - Duration::from_millis(20);
        let mut message = recorded("rgb8");
        message["header"]["stamp"] = json!({
            "sec": exposed.as_secs(),
            "nanosec": exposed.subsec_nanos(),
        });
        let received_us = clock.now_us();
        let stamp_us = hub.receive(0, &message).unwrap();
        let age_us = received_us - stamp_us;
        assert!(
            (15_000..=60_000).contains(&age_us),
            "the frame is {age_us} us old, not about 20 ms"
        );

        let capture = hub.take_capture().unwrap();
        assert_eq!(capture.capture_time_us(), stamp_us);
        assert_eq!(stamps(&capture), [("scene", stamp_us)]);
    }

    #[test]
    fn a_stamp_from_before_the_robot_clock_is_refused() {
        let hub =
            CameraHub::with_converter(&[entry("scene", ImageType::Image)], 0, Box::new(|_| -5));
        assert_eq!(
            hub.receive(0, &recorded("rgb8")).unwrap_err(),
            FrameRefused::BeforeClock {
                capture_time_us: -5
            }
        );
        assert_eq!(hub.stats()[0].1.refused, 1);
        assert!(hub.take_capture().is_none());
    }

    #[test]
    fn a_capture_takes_the_reference_frame_and_the_nearest_of_every_other_camera() {
        let hub = two_cameras();
        for offset in [0, 10_000, 20_000, 30_000] {
            hub.receive(1, &stamped("bgr8", offset)).unwrap();
        }
        hub.receive(0, &stamped("rgb8", 18_000)).unwrap();

        let capture = hub.take_capture().unwrap();
        assert_eq!(capture.capture_time_us(), 18_000, "the reference's stamp");
        assert_eq!(
            stamps(&capture),
            [("scene", 18_000), ("wrist", 20_000)],
            "each frame keeps its own stamp"
        );
        assert_eq!(capture.frames()[1].data, rgb(&PIXELS));
        assert!(hub.take_capture().is_none(), "the reference is taken once");

        // The wrist never sends a frame again, nor one before it.
        hub.receive(0, &stamped("rgb8", 40_000)).unwrap();
        let capture = hub.take_capture().unwrap();
        assert_eq!(stamps(&capture), [("scene", 40_000), ("wrist", 30_000)]);
        hub.receive(0, &stamped("rgb8", 50_000)).unwrap();
        let capture = hub.take_capture().unwrap();
        assert_eq!(
            stamps(&capture),
            [("scene", 50_000)],
            "a camera with nothing new is left out"
        );

        let stats = hub.stats();
        assert_eq!(stats[0].0, "scene");
        assert_eq!(stats[0].1.sent, 3);
        assert_eq!(stats[1].1.received, 4);
        assert_eq!(stats[1].1.sent, 2);
    }

    #[test]
    fn of_two_frames_as_near_the_newer_is_taken() {
        let hub = two_cameras();
        hub.receive(1, &stamped("rgb8", 10_000)).unwrap();
        hub.receive(1, &stamped("rgb8", 20_000)).unwrap();
        hub.receive(0, &stamped("rgb8", 15_000)).unwrap();
        assert_eq!(
            stamps(&hub.take_capture().unwrap()),
            [("scene", 15_000), ("wrist", 20_000)]
        );
    }

    #[test]
    fn the_reference_gives_its_newest_frame_and_skips_the_ones_before() {
        let hub = two_cameras();
        for offset in [10_000, 20_000, 30_000] {
            hub.receive(0, &stamped("rgb8", offset)).unwrap();
        }
        assert_eq!(stamps(&hub.take_capture().unwrap()), [("scene", 30_000)]);
        assert!(hub.take_capture().is_none());
    }

    #[test]
    fn a_frame_not_newer_than_its_camera_is_refused() {
        let hub = two_cameras();
        hub.receive(0, &stamped("rgb8", 20_000)).unwrap();
        for offset in [20_000, 10_000] {
            assert_eq!(
                hub.receive(0, &stamped("rgb8", offset)).unwrap_err(),
                FrameRefused::NotNewer {
                    capture_time_us: offset,
                    newest_us: 20_000
                }
            );
        }
        let stats = hub.stats()[0].1;
        assert_eq!((stats.received, stats.not_newer, stats.refused), (1, 2, 0));
    }

    #[test]
    fn a_camera_keeps_its_recent_frames_only() {
        let hub = two_cameras();
        for i in 0..(RING_FRAMES as i64 + 4) {
            hub.receive(1, &stamped("rgb8", i * 1_000)).unwrap();
        }
        // The nearest kept to 0 is the oldest left in the ring.
        hub.receive(0, &stamped("rgb8", 0)).unwrap();
        assert_eq!(
            stamps(&hub.take_capture().unwrap()),
            [("scene", 0), ("wrist", 4_000)]
        );
    }

    #[test]
    fn a_bad_message_is_counted_and_the_camera_goes_on() {
        let hub = two_cameras();
        let mut bad = stamped("rgb8", 5_000);
        bad["encoding"] = json!("rgba8");
        for _ in 0..3 {
            assert!(matches!(
                hub.receive(0, &bad).unwrap_err(),
                FrameRefused::Decode(DecodeError::Encoding(_))
            ));
        }
        hub.receive(0, &stamped("rgb8", 6_000)).unwrap();
        let stats = hub.stats()[0].1;
        assert_eq!((stats.refused, stats.received), (3, 1));
    }

    #[test]
    fn cameras_of_both_message_types_are_grouped() {
        let hub = CameraHub::with_converter(
            &[
                entry("scene", ImageType::CompressedImage),
                entry("wrist", ImageType::Image),
            ],
            0,
            since_t0(),
        );
        hub.receive(1, &stamped("mono8", 1_000)).unwrap();
        hub.receive(0, &stamped("png", 2_000)).unwrap();
        let capture = hub.take_capture().unwrap();
        assert_eq!(stamps(&capture), [("scene", 2_000), ("wrist", 1_000)]);
    }

    #[test]
    fn the_schedule_is_the_trigger_the_rate_or_the_models_rate() {
        let cameras = [
            entry("scene", ImageType::Image),
            entry("wrist", ImageType::Image),
        ];
        let section = |hz: Option<f64>, trigger: Option<&str>| CaptureSection {
            hz,
            trigger: trigger.map(Into::into),
        };
        assert_eq!(
            schedule(&section(None, Some("wrist")), &cameras, Some(10.0)),
            Ok((Schedule::Trigger, 1))
        );
        assert_eq!(
            schedule(&section(Some(15.0), None), &cameras, Some(10.0)),
            Ok((Schedule::Hz(15.0), 0))
        );
        assert_eq!(
            schedule(&section(None, None), &cameras, Some(10.0)),
            Ok((Schedule::Hz(10.0), 0))
        );
        assert!(schedule(&section(None, None), &cameras, None)
            .unwrap_err()
            .contains("states no rate"));
        assert!(schedule(&section(None, None), &cameras, Some(0.0)).is_err());
        assert!(schedule(&section(None, Some("top")), &cameras, None).is_err());
    }

    #[test]
    fn a_trigger_loop_sends_a_capture_per_reference_frame() {
        let hub = Arc::new(two_cameras());
        let (tx, rx) = mpsc::channel();
        let captures = CaptureLoop::start(Arc::clone(&hub), Schedule::Trigger, move |c| {
            tx.send(c).map_err(|e| e.to_string())
        });
        hub.receive(1, &stamped("rgb8", 9_000)).unwrap();
        for offset in [10_000, 20_000] {
            hub.receive(0, &stamped("rgb8", offset)).unwrap();
            let capture = rx.recv_timeout(Duration::from_secs(5)).unwrap();
            assert_eq!(capture.capture_time_us(), offset);
        }
        let stats = captures.stop();
        assert_eq!(stats.captures, 2);
        assert_eq!(stats.idle_ticks, 0);
    }

    #[test]
    fn a_rate_loop_sends_only_new_reference_frames_and_counts_idle_ticks() {
        let hub = Arc::new(two_cameras());
        let (tx, rx) = mpsc::channel();
        let captures = CaptureLoop::start(Arc::clone(&hub), Schedule::Hz(200.0), move |c| {
            tx.send(c).map_err(|e| e.to_string())
        });
        hub.receive(0, &stamped("rgb8", 10_000)).unwrap();
        let capture = rx.recv_timeout(Duration::from_secs(5)).unwrap();
        assert_eq!(capture.capture_time_us(), 10_000);
        thread::sleep(Duration::from_millis(50));
        assert!(rx.try_recv().is_err(), "the frame is sent once");
        assert!(captures.stats().idle_ticks > 0);

        hub.receive(0, &stamped("rgb8", 20_000)).unwrap();
        let capture = rx.recv_timeout(Duration::from_secs(5)).unwrap();
        assert_eq!(capture.capture_time_us(), 20_000);
        assert_eq!(captures.stop().captures, 2);
    }

    #[test]
    fn a_send_that_fails_is_counted_and_the_loop_goes_on() {
        let hub = Arc::new(two_cameras());
        let (tx, rx) = mpsc::channel();
        let captures = CaptureLoop::start(Arc::clone(&hub), Schedule::Trigger, move |c| {
            let _ = tx.send(c.capture_time_us());
            Err("not connected".into())
        });
        for offset in [10_000, 20_000] {
            hub.receive(0, &stamped("rgb8", offset)).unwrap();
            assert_eq!(rx.recv_timeout(Duration::from_secs(5)).unwrap(), offset);
        }
        let stats = captures.stop();
        assert_eq!((stats.captures, stats.send_errors), (0, 2));
    }
}
