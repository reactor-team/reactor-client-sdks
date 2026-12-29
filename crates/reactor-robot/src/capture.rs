//! One observation of the robot: the frames of its cameras and its state,
//! under one stamp.
//!
//! The model pairs a robot's frames and state by `capture_time_us`. When they
//! carry one stamp, read once at the instant the robot captured them, the
//! model pairs them exactly; when each is stamped as it happens to be sent,
//! they drift apart and the model sees skew that was never there. A
//! [`Capture`] reads the [`Clock`] once, when it is created, and gives that
//! stamp to every frame and to the state added to it.
//!
//! A camera whose driver stamps its frames in hardware can pass that stamp
//! instead, already converted to the robot's clock, with
//! [`Capture::frame_at`].

use serde_json::Value;

use crate::clock::Clock;

/// How the pixels of an [`Image`] are laid out.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum PixelFormat {
    /// Three bytes per pixel, red, green and blue, rows top to bottom with no
    /// padding between them: `width * height * 3` bytes.
    Rgb8,
}

impl PixelFormat {
    /// Bytes per pixel.
    pub fn bytes_per_pixel(self) -> usize {
        match self {
            PixelFormat::Rgb8 => 3,
        }
    }
}

/// A camera image borrowed from the caller.
///
/// [`Capture::frame`] copies it, so the caller may reuse or free the buffer as
/// soon as that call returns.
#[derive(Debug, Clone, Copy)]
pub struct Image<'a> {
    /// Width in pixels.
    pub width: u32,
    /// Height in pixels.
    pub height: u32,
    /// Layout of `data`.
    pub format: PixelFormat,
    /// The pixels, `width * height * format.bytes_per_pixel()` bytes.
    pub data: &'a [u8],
}

impl<'a> Image<'a> {
    /// An RGB8 image: `data` holds `width * height * 3` bytes.
    pub fn rgb8(width: u32, height: u32, data: &'a [u8]) -> Self {
        Self {
            width,
            height,
            format: PixelFormat::Rgb8,
            data,
        }
    }
}

/// A frame held by a [`Capture`]: its own copy of the pixels, and its stamp.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CapturedFrame {
    /// The camera track this frame belongs to.
    pub track: String,
    /// Width in pixels.
    pub width: u32,
    /// Height in pixels.
    pub height: u32,
    /// Layout of `data`.
    pub format: PixelFormat,
    /// The pixels, copied from the caller's [`Image`].
    pub data: Vec<u8>,
    /// Microseconds on the robot's [`Clock`]: the capture's stamp, or the one
    /// passed to [`Capture::frame_at`].
    pub capture_time_us: i64,
}

/// Why a [`Capture`] refused a frame or a state.
///
/// A refused call leaves the capture as it was.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum CaptureError {
    /// The image has a zero width or height.
    #[error("frame for track {track:?} is empty ({width}x{height})")]
    EmptyImage {
        /// The track the frame was for.
        track: String,
        /// Width in pixels.
        width: u32,
        /// Height in pixels.
        height: u32,
    },
    /// The buffer does not hold `width * height * bytes_per_pixel` bytes.
    #[error("frame for track {track:?} has {actual} bytes; {width}x{height} {format:?} needs {expected}")]
    WrongBufferSize {
        /// The track the frame was for.
        track: String,
        /// Width in pixels.
        width: u32,
        /// Height in pixels.
        height: u32,
        /// The image's pixel format.
        format: PixelFormat,
        /// The bytes the dimensions and format need.
        expected: usize,
        /// The bytes the buffer holds.
        actual: usize,
    },
    /// The capture already holds a frame for this track under the same stamp.
    #[error("capture already has a frame for track {track:?} with the same stamp")]
    DuplicateTrack {
        /// The track the frame was for.
        track: String,
    },
    /// The explicit stamp is negative; the robot's clock never is.
    #[error("frame for track {track:?} has a negative capture_time_us ({capture_time_us})")]
    NegativeStamp {
        /// The track the frame was for.
        track: String,
        /// The stamp that was passed.
        capture_time_us: i64,
    },
    /// The state is not a JSON object.
    #[error("robot state must be a JSON object, got {kind}")]
    StateNotObject {
        /// The JSON kind that was passed: `null`, `bool`, `number`,
        /// `string` or `array`.
        kind: &'static str,
    },
}

/// One observation of the robot, under one stamp.
///
/// Created with [`Capture::new`], which reads the [`Clock`] once. Every frame
/// added with [`frame`](Capture::frame), and the state added with
/// [`state`](Capture::state), carry that reading as their `capture_time_us`,
/// however long after it they are added. Capture first, then read the
/// cameras and the joints, as close together as the hardware allows.
///
/// A capture holds one state and one frame per track, plus any past frames
/// ([`Capture::frame_at`]). It owns copies of everything added to it, and is
/// not tied to the buffers it was given.
#[derive(Debug, Clone, PartialEq)]
pub struct Capture {
    capture_time_us: i64,
    frames: Vec<CapturedFrame>,
    state: Option<Value>,
}

impl Capture {
    /// Starts a capture stamped with one reading of `clock`.
    ///
    /// Captures started one after another get stamps that never decrease,
    /// since the clock is monotonic; they increase whenever at least a
    /// microsecond passes between them.
    pub fn new(clock: &Clock) -> Self {
        Self {
            capture_time_us: clock.now_us(),
            frames: Vec::new(),
            state: None,
        }
    }

    /// Starts a capture with a stamp read before, for an observation whose
    /// instant is known rather than now: a recording played back, or a state
    /// stamped by its driver.
    ///
    /// `capture_time_us` must already be on the robot's [`Clock`]; the frames
    /// and the state added to the capture carry it as [`Capture::new`]'s do.
    /// Returns `None` for a stamp below zero, which the robot's clock never
    /// reads.
    pub fn at(capture_time_us: i64) -> Option<Self> {
        (capture_time_us >= 0).then(|| Self {
            capture_time_us,
            frames: Vec::new(),
            state: None,
        })
    }

    /// The stamp of this capture: microseconds on the robot's [`Clock`].
    pub fn capture_time_us(&self) -> i64 {
        self.capture_time_us
    }

    /// Adds the frame of `track`, stamped with the capture's stamp.
    ///
    /// Copies `image.data` once; the caller's buffer may be reused as soon as
    /// this returns.
    ///
    /// # Errors
    ///
    /// [`CaptureError::EmptyImage`] for a zero width or height,
    /// [`CaptureError::WrongBufferSize`] when the buffer does not match the
    /// dimensions and format, and [`CaptureError::DuplicateTrack`] when the
    /// capture already has a frame for `track` with the capture's stamp.
    pub fn frame(&mut self, track: &str, image: Image<'_>) -> Result<(), CaptureError> {
        self.push_frame(track, image, self.capture_time_us)
    }

    /// Adds the frame of `track` with its own stamp, for a camera stamped in
    /// hardware.
    ///
    /// `capture_time_us` must already be on the robot's [`Clock`]: the model
    /// pairs it against the other tracks and the state, which carry the
    /// capture's stamp. Otherwise behaves as [`frame`](Capture::frame).
    ///
    /// The stamp may be earlier or later than the capture's: a capture is
    /// stamped when it opens, and a camera read after that, as a capture
    /// loop reads its cameras within part of its period, exposes its frame
    /// later. Any non-negative stamp is kept as given; the model joins it to
    /// the capture while it is within the model's `sync_tolerance_ms` of the
    /// capture's stamp, either way, and a stamp far from every other track's
    /// makes the model start its synchronizer over.
    ///
    /// More frames of one track, each under a stamp of its own, are its past
    /// frames, for a model that observes a history. Only a stepped robot sends
    /// them ([`SendError::PastFrames`](crate::SendError::PastFrames)).
    ///
    /// # Errors
    ///
    /// The errors of [`frame`](Capture::frame), and
    /// [`CaptureError::NegativeStamp`] for a stamp below zero.
    pub fn frame_at(
        &mut self,
        track: &str,
        image: Image<'_>,
        capture_time_us: i64,
    ) -> Result<(), CaptureError> {
        if capture_time_us < 0 {
            return Err(CaptureError::NegativeStamp {
                track: track.to_owned(),
                capture_time_us,
            });
        }
        self.push_frame(track, image, capture_time_us)
    }

    /// Sets the robot's state for this capture, replacing any set before.
    ///
    /// The state carries the capture's stamp.
    ///
    /// # Errors
    ///
    /// [`CaptureError::StateNotObject`] when `state` is not a JSON object.
    pub fn state(&mut self, state: Value) -> Result<(), CaptureError> {
        let kind = match &state {
            Value::Object(_) => {
                self.state = Some(state);
                return Ok(());
            }
            Value::Null => "null",
            Value::Bool(_) => "bool",
            Value::Number(_) => "number",
            Value::String(_) => "string",
            Value::Array(_) => "array",
        };
        Err(CaptureError::StateNotObject { kind })
    }

    /// The frames added so far, in the order they were added.
    pub fn frames(&self) -> &[CapturedFrame] {
        &self.frames
    }

    /// Whether `frame`, one of this capture's, is the past of a newer one of
    /// its track.
    pub(crate) fn is_past(&self, frame: &CapturedFrame) -> bool {
        self.frames.iter().any(|other| {
            other.track == frame.track && other.capture_time_us > frame.capture_time_us
        })
    }

    /// The state set with [`state`](Capture::state), if any.
    pub fn captured_state(&self) -> Option<&Value> {
        self.state.as_ref()
    }

    /// The frames and the state, taken out of the capture.
    pub fn into_parts(self) -> (Vec<CapturedFrame>, Option<Value>) {
        (self.frames, self.state)
    }

    fn push_frame(
        &mut self,
        track: &str,
        image: Image<'_>,
        capture_time_us: i64,
    ) -> Result<(), CaptureError> {
        let Image {
            width,
            height,
            format,
            data,
        } = image;
        if width == 0 || height == 0 {
            return Err(CaptureError::EmptyImage {
                track: track.to_owned(),
                width,
                height,
            });
        }
        let expected = (width as usize)
            .checked_mul(height as usize)
            .and_then(|pixels| pixels.checked_mul(format.bytes_per_pixel()));
        if expected != Some(data.len()) {
            return Err(CaptureError::WrongBufferSize {
                track: track.to_owned(),
                width,
                height,
                format,
                expected: expected.unwrap_or(usize::MAX),
                actual: data.len(),
            });
        }
        let same = |f: &CapturedFrame| f.track == track && f.capture_time_us == capture_time_us;
        if self.frames.iter().any(same) {
            return Err(CaptureError::DuplicateTrack {
                track: track.to_owned(),
            });
        }
        self.frames.push(CapturedFrame {
            track: track.to_owned(),
            width,
            height,
            format,
            data: data.to_vec(),
            capture_time_us,
        });
        Ok(())
    }
}
