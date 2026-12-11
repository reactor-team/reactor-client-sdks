//! Playing a recorded robot back to a model, with faults injected on the way.
//!
//! A robot policy has to cope with what a real robot's link does to its
//! input: a camera that falls behind, frames that never arrive, stamps that
//! go back, a network that drops for a moment. Waiting for a robot to do each of
//! these on cue does not work, so a [`Recording`] of one is played back
//! instead, with each fault injected at a known capture, and what the model
//! made of it read from its `robot_status`.
//!
//! # The recording
//!
//! A directory holding [`CAPTURES_FILE`], one capture per line, oldest first,
//! and the frames it names as raw RGB8 files (`width * height * 3` bytes,
//! rows top to bottom):
//!
//! ```text
//! {"capture_time_us": 1000000, "state": {"joints": [0.1, 0.2]},
//!  "frames": {"scene": {"file": "scene/000000.rgb", "width": 640, "height": 480},
//!             "wrist": {"file": "wrist/000000.rgb", "width": 320, "height": 240,
//!                       "capture_time_us": 998500}}}
//! ```
//!
//! `capture_time_us` is the capture's stamp on the recording robot's clock,
//! and must increase from one line to the next. A frame stamped in hardware
//! keeps its own `capture_time_us`; the others carry the capture's. `state`
//! is optional, and so is any camera on any line. Paths are relative to the
//! directory.
//!
//! # Stamps and rate
//!
//! Captures leave at the rate they were recorded: each one as long after the
//! first as its stamp is after the first stamp. Every stamp keeps its
//! distance from the first one, so the model sees the original stamps and
//! their skew, moved as a whole onto the replaying robot's [`Clock`] so that
//! the first capture is stamped as it leaves.
//!
//! # Faults
//!
//! Each [`Fault`] names a track, a camera or [`STATE_TRACK`], or every track
//! with [`ALL_TRACKS`], and the captures it applies to, by index in the
//! recording:
//!
//! - [`Fault::Delay`] sends the track's items later than recorded, with their
//!   own stamps: a camera that lags behind the others.
//! - [`Fault::Drop`] never sends some of the track's items: frames lost on the
//!   way.
//! - [`Fault::Shift`] moves the track's stamps: a clock that is off, or that
//!   goes back, whose stamps the model then drops as stale.
//! - [`Fault::Cut`] takes the link down for a while: the frames that would
//!   have left meanwhile are lost, as media over RTP is, and the states are
//!   held and delivered when the link is back, as the reliable data channel
//!   does.
//!
//! [`schedule`] turns a recording and its faults into the sends of a
//! [`Schedule`], with no clock and no network, and [`play`] sends them at
//! their time.

use std::collections::{BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::thread;
use std::time::Duration;

use serde_json::{Map, Value};

use crate::capture::{Capture, CaptureError, Image, PixelFormat};
use crate::clock::Clock;
use crate::send::SendError;

/// The file of a recording directory that lists its captures.
pub const CAPTURES_FILE: &str = "captures.jsonl";

/// The name a fault gives the robot's state, as against a camera.
pub const STATE_TRACK: &str = "state";

/// The name a fault gives every track, the state included.
pub const ALL_TRACKS: &str = "*";

/// Why a recording, a fault or a replay was refused.
#[derive(Debug, thiserror::Error)]
pub enum ReplayError {
    /// A file of the recording could not be read.
    #[error("cannot read {path}: {source}")]
    Io {
        /// The file.
        path: PathBuf,
        /// What reading it failed with.
        source: std::io::Error,
    },
    /// A line of [`CAPTURES_FILE`] is not a capture.
    #[error("{path}:{line}: {message}")]
    Recording {
        /// The file.
        path: PathBuf,
        /// The line, counted from 1.
        line: usize,
        /// What is wrong with it.
        message: String,
    },
    /// A frame file does not hold `width * height * 3` bytes.
    #[error("{} holds {size} bytes; {width}x{height} RGB8 needs {}", file.display(), u64::from(*width) * u64::from(*height) * 3)]
    FrameSize {
        /// The file.
        file: PathBuf,
        /// The frame's width, as its line says.
        width: u32,
        /// The frame's height, as its line says.
        height: u32,
        /// The bytes the file holds.
        size: u64,
    },
    /// The recording holds no capture.
    #[error("the recording has no capture")]
    Empty,
    /// A fault could not be read, or names what the recording does not have.
    #[error("fault {spec:?}: {message}")]
    Fault {
        /// The fault as it was written.
        spec: String,
        /// What is wrong with it.
        message: String,
    },
    /// A stamp or a send time the recording and its faults come to does not
    /// fit in the `i64` microseconds a replay works in: the recording spans
    /// more than that, or a shift, a delay or a cut takes it past the end.
    #[error("{what} comes to {value} us, outside the i64 microseconds a replay can hold")]
    Range {
        /// What overflowed: a send time, a stamp, a cut's end.
        what: &'static str,
        /// The value it came to.
        value: i128,
    },
    /// A recorded frame or state was refused by its capture.
    #[error(transparent)]
    Capture(#[from] CaptureError),
    /// The robot refused a capture: it is no longer connected, or did not
    /// publish one of the recording's cameras.
    #[error(transparent)]
    Send(#[from] SendError),
}

/// A frame of a [`RecordedCapture`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecordedFrame {
    /// The camera.
    pub track: String,
    /// Width in pixels.
    pub width: u32,
    /// Height in pixels.
    pub height: u32,
    /// Its stamp on the recording robot's clock: its own, or its capture's.
    pub capture_time_us: i64,
    /// The file holding its RGB8 pixels.
    pub file: PathBuf,
}

/// One capture of a [`Recording`].
#[derive(Debug, Clone, PartialEq)]
pub struct RecordedCapture {
    /// Its stamp on the recording robot's clock.
    pub capture_time_us: i64,
    /// Its frames, at most one per camera, in the order the line lists them.
    pub frames: Vec<RecordedFrame>,
    /// The robot's state, if it was recorded.
    pub state: Option<Value>,
}

/// A recorded robot: its captures, oldest first, stamps increasing.
#[derive(Debug, Clone, PartialEq)]
pub struct Recording {
    /// The captures.
    pub captures: Vec<RecordedCapture>,
}

impl Recording {
    /// Reads the recording in `dir`: its [`CAPTURES_FILE`], and the size of
    /// every frame file it names. The pixels are read as they are sent.
    ///
    /// # Errors
    ///
    /// [`ReplayError::Io`] when a file cannot be read,
    /// [`ReplayError::Recording`] for a line that is not a capture,
    /// [`ReplayError::FrameSize`] for a frame file of the wrong size, and
    /// [`ReplayError::Empty`] when there is no capture.
    pub fn load(dir: &Path) -> Result<Recording, ReplayError> {
        let path = dir.join(CAPTURES_FILE);
        let text = std::fs::read_to_string(&path).map_err(|source| ReplayError::Io {
            path: path.clone(),
            source,
        })?;
        let recording = Recording::parse(dir, &text).map_err(|error| match error {
            ReplayError::Recording { line, message, .. } => ReplayError::Recording {
                path: path.clone(),
                line,
                message,
            },
            other => other,
        })?;
        for frame in recording.captures.iter().flat_map(|c| &c.frames) {
            let size = std::fs::metadata(&frame.file)
                .map_err(|source| ReplayError::Io {
                    path: frame.file.clone(),
                    source,
                })?
                .len();
            let expected = u64::from(frame.width) * u64::from(frame.height) * 3;
            if size != expected {
                return Err(ReplayError::FrameSize {
                    file: frame.file.clone(),
                    width: frame.width,
                    height: frame.height,
                    size,
                });
            }
        }
        Ok(recording)
    }

    /// Parses the lines of a [`CAPTURES_FILE`], with frame paths relative to
    /// `dir`. Blank lines are skipped. Reads no frame file.
    ///
    /// # Errors
    ///
    /// [`ReplayError::Recording`], its path left empty, for a line that is
    /// not a capture or whose stamp does not increase;
    /// [`ReplayError::Empty`] when there is no capture.
    pub fn parse(dir: &Path, text: &str) -> Result<Recording, ReplayError> {
        let mut captures: Vec<RecordedCapture> = Vec::new();
        for (index, raw) in text.lines().enumerate() {
            if raw.trim().is_empty() {
                continue;
            }
            let line = index + 1;
            let fail = |message: String| ReplayError::Recording {
                path: PathBuf::new(),
                line,
                message,
            };
            let capture = parse_capture(dir, raw).map_err(fail)?;
            if let Some(last) = captures.last() {
                if capture.capture_time_us <= last.capture_time_us {
                    return Err(fail(format!(
                        "capture_time_us {} does not increase on {}",
                        capture.capture_time_us, last.capture_time_us
                    )));
                }
            }
            captures.push(capture);
        }
        if captures.is_empty() {
            return Err(ReplayError::Empty);
        }
        Ok(Recording { captures })
    }

    /// The cameras the recording holds frames of, in the order they first
    /// appear.
    pub fn cameras(&self) -> Vec<String> {
        let mut cameras: Vec<String> = Vec::new();
        for frame in self.captures.iter().flat_map(|c| &c.frames) {
            if !cameras.contains(&frame.track) {
                cameras.push(frame.track.clone());
            }
        }
        cameras
    }

    /// Whether any capture holds a state.
    pub fn has_state(&self) -> bool {
        self.captures.iter().any(|c| c.state.is_some())
    }
}

fn parse_capture(dir: &Path, raw: &str) -> Result<RecordedCapture, String> {
    let value: Value = serde_json::from_str(raw).map_err(|e| format!("not JSON: {e}"))?;
    let object = value
        .as_object()
        .ok_or_else(|| "a capture must be a JSON object".to_string())?;
    let capture_time_us = integer(object, "capture_time_us")?
        .ok_or_else(|| "capture_time_us is missing".to_string())?;
    let state = match object.get("state") {
        None | Some(Value::Null) => None,
        Some(state @ Value::Object(_)) => Some(state.clone()),
        Some(other) => return Err(format!("state must be a JSON object, got {other}")),
    };
    let mut frames = Vec::new();
    match object.get("frames") {
        None | Some(Value::Null) => {}
        Some(Value::Object(by_track)) => {
            for (track, frame) in by_track {
                frames.push(parse_frame(dir, track, frame, capture_time_us)?);
            }
        }
        Some(other) => return Err(format!("frames must be a JSON object, got {other}")),
    }
    Ok(RecordedCapture {
        capture_time_us,
        frames,
        state,
    })
}

fn parse_frame(
    dir: &Path,
    track: &str,
    frame: &Value,
    capture_time_us: i64,
) -> Result<RecordedFrame, String> {
    if track == STATE_TRACK || track == ALL_TRACKS {
        return Err(format!("{track:?} cannot name a camera"));
    }
    let object = frame
        .as_object()
        .ok_or_else(|| format!("frame {track:?} must be a JSON object"))?;
    let file = object
        .get("file")
        .and_then(Value::as_str)
        .ok_or_else(|| format!("frame {track:?}: file must be a string"))?;
    let dimension = |name: &str| -> Result<u32, String> {
        integer(object, name)?
            .and_then(|v| u32::try_from(v).ok())
            .filter(|v| *v > 0)
            .ok_or_else(|| format!("frame {track:?}: {name} must be an integer above zero"))
    };
    Ok(RecordedFrame {
        track: track.to_owned(),
        width: dimension("width")?,
        height: dimension("height")?,
        capture_time_us: integer(object, "capture_time_us")
            .map_err(|e| format!("frame {track:?}: {e}"))?
            .unwrap_or(capture_time_us),
        file: dir.join(file),
    })
}

/// The integer at `name`, `None` when absent or null.
fn integer(object: &Map<String, Value>, name: &str) -> Result<Option<i64>, String> {
    match object.get(name) {
        None | Some(Value::Null) => Ok(None),
        Some(value) => value
            .as_i64()
            .or_else(|| {
                value
                    .as_f64()
                    .filter(|f| f.fract() == 0.0 && f.abs() < 9.0e15)
                    .map(|f| f as i64)
            })
            .map(Some)
            .ok_or_else(|| format!("{name} must be an integer, got {value}")),
    }
}

/// The captures a fault applies to, by index in the recording: from `from`,
/// up to but not including `to`, or to the end.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Window {
    /// The first capture.
    pub from: usize,
    /// The capture after the last one; `None` for the end of the recording.
    pub to: Option<usize>,
}

impl Window {
    /// Whether capture `index` is in the window.
    pub fn contains(&self, index: usize) -> bool {
        index >= self.from && self.to.is_none_or(|to| index < to)
    }
}

/// A fault injected into a replay.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Fault {
    /// The track's items leave `delay_us` later than recorded, with their own
    /// stamps.
    Delay {
        /// A camera, [`STATE_TRACK`] or [`ALL_TRACKS`].
        track: String,
        /// How much later, zero or more.
        delay_us: i64,
        /// The captures it applies to.
        window: Window,
    },
    /// One of every `every` items of the track never leaves, counted from the
    /// window's start: the last of each run of `every`. `1` drops them all.
    /// Only the captures that hold an item of the track count, so a camera
    /// missing from some captures still loses one in every `every` of its
    /// frames; with [`ALL_TRACKS`], each track is counted on its own.
    Drop {
        /// A camera, [`STATE_TRACK`] or [`ALL_TRACKS`].
        track: String,
        /// One in how many; one or more.
        every: u32,
        /// The captures it applies to.
        window: Window,
    },
    /// The track's stamps move by `shift_us`, later when positive. A shift
    /// back puts the stamps behind those the model already took, and it drops
    /// them as stale.
    Shift {
        /// A camera, [`STATE_TRACK`] or [`ALL_TRACKS`].
        track: String,
        /// How far.
        shift_us: i64,
        /// The captures it applies to.
        window: Window,
    },
    /// The link goes down when capture `at` would leave, for `duration_us`:
    /// the frames due meanwhile are lost, and the states are held until it is
    /// back.
    Cut {
        /// The capture the cut starts at.
        at: usize,
        /// How long the link stays down, above zero.
        duration_us: i64,
    },
}

impl Fault {
    /// Reads a delay, `TRACK=MS[@FROM[..TO]]`: e.g. `wrist=250@60..120`.
    ///
    /// # Errors
    ///
    /// [`ReplayError::Fault`] for a spec of another shape or a negative delay.
    pub fn delay(spec: &str) -> Result<Fault, ReplayError> {
        let (track, value, window) = track_value_window(spec)?;
        let delay_us = millis_to_us(spec, value)?;
        if delay_us < 0 {
            return Err(fault(spec, "a delay cannot be negative"));
        }
        Ok(Fault::Delay {
            track,
            delay_us,
            window,
        })
    }

    /// Reads a drop, `TRACK=N[@FROM[..TO]]`: e.g. `wrist=3` drops one frame in
    /// three, `scene=1@100..130` every frame of thirty captures.
    ///
    /// # Errors
    ///
    /// [`ReplayError::Fault`] for a spec of another shape or an `N` below one.
    pub fn drop(spec: &str) -> Result<Fault, ReplayError> {
        let (track, value, window) = track_value_window(spec)?;
        let every = value
            .parse::<u32>()
            .ok()
            .filter(|n| *n >= 1)
            .ok_or_else(|| fault(spec, "N must be an integer of one or more"))?;
        Ok(Fault::Drop {
            track,
            every,
            window,
        })
    }

    /// Reads a shift, `TRACK=MS[@FROM[..TO]]`: e.g. `scene=-40` or
    /// `*=-20000@200` for a clock that goes 20 s back at capture 200.
    ///
    /// # Errors
    ///
    /// [`ReplayError::Fault`] for a spec of another shape.
    pub fn shift(spec: &str) -> Result<Fault, ReplayError> {
        let (track, value, window) = track_value_window(spec)?;
        Ok(Fault::Shift {
            track,
            shift_us: millis_to_us(spec, value)?,
            window,
        })
    }

    /// Reads a cut, `INDEX:MS`: e.g. `150:800`, the link down for 800 ms
    /// from capture 150.
    ///
    /// # Errors
    ///
    /// [`ReplayError::Fault`] for a spec of another shape or a duration that
    /// is not above zero.
    pub fn cut(spec: &str) -> Result<Fault, ReplayError> {
        let (at, millis) = spec
            .split_once(':')
            .ok_or_else(|| fault(spec, "expected INDEX:MS"))?;
        let at = at
            .parse::<usize>()
            .map_err(|_| fault(spec, "INDEX must be a capture index"))?;
        let duration_us = millis_to_us(spec, millis)?;
        if duration_us <= 0 {
            return Err(fault(spec, "a cut must last more than zero"));
        }
        Ok(Fault::Cut { at, duration_us })
    }

    /// The track the fault names; `None` for a cut, which names none.
    pub fn track(&self) -> Option<&str> {
        match self {
            Fault::Delay { track, .. } | Fault::Drop { track, .. } | Fault::Shift { track, .. } => {
                Some(track)
            }
            Fault::Cut { .. } => None,
        }
    }
}

fn fault(spec: &str, message: impl Into<String>) -> ReplayError {
    ReplayError::Fault {
        spec: spec.to_owned(),
        message: message.into(),
    }
}

/// Splits `TRACK=VALUE[@FROM[..TO]]`.
fn track_value_window(spec: &str) -> Result<(String, &str, Window), ReplayError> {
    let (track, rest) = spec
        .split_once('=')
        .ok_or_else(|| fault(spec, "expected TRACK=VALUE[@FROM[..TO]]"))?;
    if track.is_empty() {
        return Err(fault(spec, "the track is empty"));
    }
    let (value, window) = match rest.split_once('@') {
        None => (rest, Window::default()),
        Some((value, range)) => (value, parse_window(spec, range)?),
    };
    Ok((track.to_owned(), value, window))
}

fn parse_window(spec: &str, range: &str) -> Result<Window, ReplayError> {
    let index = |s: &str| {
        s.parse::<usize>()
            .map_err(|_| fault(spec, format!("{s:?} is not a capture index")))
    };
    let window = match range.split_once("..") {
        None => Window {
            from: index(range)?,
            to: None,
        },
        Some((from, to)) => Window {
            from: index(from)?,
            to: Some(index(to)?),
        },
    };
    if window.to.is_some_and(|to| to <= window.from) {
        return Err(fault(spec, "the window ends before it starts"));
    }
    Ok(window)
}

/// Milliseconds, whole or not, as whole microseconds.
fn millis_to_us(spec: &str, millis: &str) -> Result<i64, ReplayError> {
    millis
        .parse::<f64>()
        .ok()
        .filter(|ms| ms.is_finite() && ms.abs() < 1.0e12)
        .map(|ms| (ms * 1_000.0).round() as i64)
        .ok_or_else(|| fault(spec, format!("{millis:?} is not a number of milliseconds")))
}

/// A frame due in a [`ScheduledSend`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScheduledFrame {
    /// The capture it was recorded in, by index.
    pub capture: usize,
    /// Its index among that capture's frames.
    pub frame: usize,
    /// Its stamp, in microseconds from the recording's first stamp, shifted.
    pub stamp_us: i64,
}

/// A state due in a [`ScheduledSend`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScheduledState {
    /// The capture it was recorded in, by index.
    pub capture: usize,
    /// Its stamp, in microseconds from the recording's first stamp, shifted.
    pub stamp_us: i64,
}

/// What leaves together, as one [`Capture`]: at most one frame per camera
/// and one state, each with its own stamp.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScheduledSend {
    /// When it leaves, in microseconds from the start of the replay.
    pub at_us: i64,
    /// The frames.
    pub frames: Vec<ScheduledFrame>,
    /// The state, if one is due.
    pub state: Option<ScheduledState>,
}

impl ScheduledSend {
    /// The recording's first capture among those this send holds an item of.
    pub fn first_capture(&self) -> usize {
        self.frames
            .iter()
            .map(|f| f.capture)
            .chain(self.state.iter().map(|s| s.capture))
            .min()
            .unwrap_or(0)
    }

    /// The recording's newest capture among those this send holds an item
    /// of.
    pub fn last_capture(&self) -> usize {
        self.frames
            .iter()
            .map(|f| f.capture)
            .chain(self.state.iter().map(|s| s.capture))
            .max()
            .unwrap_or(0)
    }

    /// The stamp of the capture it is sent as: the state's when it has one,
    /// otherwise its first frame's.
    pub fn stamp_us(&self) -> i64 {
        self.state
            .as_ref()
            .map(|s| s.stamp_us)
            .or_else(|| self.frames.first().map(|f| f.stamp_us))
            .unwrap_or(0)
    }
}

/// What the faults did to a replay's items: frames and states alike.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Injected {
    /// Items never sent, by a [`Fault::Drop`].
    pub dropped: u64,
    /// Items sent later than recorded, by a [`Fault::Delay`].
    pub delayed: u64,
    /// Items whose stamp moved, by a [`Fault::Shift`].
    pub shifted: u64,
    /// Frames lost while the link was down, by a [`Fault::Cut`].
    pub lost: u64,
    /// States held while the link was down, by a [`Fault::Cut`], and sent
    /// when it was back.
    pub held: u64,
}

/// The sends of a replay, in the order they leave, and what the faults did.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Schedule {
    /// The sends.
    pub sends: Vec<ScheduledSend>,
    /// What the faults did.
    pub injected: Injected,
}

/// One item on its way to a send.
struct Item {
    at_us: i64,
    capture: usize,
    /// `None` for the state.
    frame: Option<usize>,
    stamp_us: i64,
}

/// Turns `recording` and `faults` into the sends of a replay.
///
/// Without faults every capture is one send, at its stamp's distance from
/// the first. Each item is then, in this order, dropped, shifted, delayed,
/// and lost or held by a cut whose span its send time falls in. Items due at
/// the same instant leave together, as long as no camera and no state comes
/// twice.
///
/// # Errors
///
/// [`ReplayError::Fault`] for a fault naming a track the recording does not
/// have, or a cut at a capture it does not have; [`ReplayError::Range`] when
/// a send time, a stamp or a cut's end, measured from the recording's first
/// stamp, does not fit in an `i64`.
pub fn schedule(recording: &Recording, faults: &[Fault]) -> Result<Schedule, ReplayError> {
    check_faults(recording, faults)?;
    let origin = i128::from(recording.captures[0].capture_time_us);
    let mut cuts = Vec::new();
    for f in faults {
        if let Fault::Cut { at, duration_us } = f {
            let start = i128::from(recording.captures[*at].capture_time_us) - origin;
            let end = start + i128::from(*duration_us);
            cuts.push((
                in_range("a cut's start", start)?,
                in_range("a cut's end", end)?,
            ));
        }
    }
    let cuts = merged(cuts);
    let mut injected = Injected::default();
    let mut items: Vec<Item> = Vec::new();
    // How many items of each track each drop has seen in its window, by the
    // drop's index among the faults and the track.
    let mut seen: HashMap<(usize, &str), usize> = HashMap::new();
    for (index, capture) in recording.captures.iter().enumerate() {
        let sent_at = in_range("a send time", i128::from(capture.capture_time_us) - origin)?;
        let frames = capture
            .frames
            .iter()
            .enumerate()
            .map(|(j, f)| (f.track.as_str(), Some(j), f.capture_time_us));
        let state = capture
            .state
            .as_ref()
            .map(|_| (STATE_TRACK, None, capture.capture_time_us));
        for (track, frame, stamp) in frames.chain(state) {
            let applies = |f: &&Fault| applies_to(f, track, index);
            // Every drop that applies counts the item, whether or not an
            // earlier one already dropped it.
            let mut dropped = false;
            for (rule, f) in faults.iter().enumerate() {
                if let Fault::Drop { every, .. } = f {
                    if applies(&f) {
                        let position = seen.entry((rule, track)).or_insert(0);
                        dropped |= *position % *every as usize == *every as usize - 1;
                        *position += 1;
                    }
                }
            }
            if dropped {
                injected.dropped += 1;
                continue;
            }
            let mut stamp_us = i128::from(stamp) - origin;
            let mut at_us = i128::from(sent_at);
            let (mut shifted, mut delayed) = (false, false);
            for f in faults.iter().filter(applies) {
                match f {
                    Fault::Shift { shift_us, .. } => {
                        stamp_us += i128::from(*shift_us);
                        shifted = true;
                    }
                    Fault::Delay { delay_us, .. } => {
                        at_us += i128::from(*delay_us);
                        delayed = true;
                    }
                    _ => {}
                }
            }
            let stamp_us = in_range("a stamp", stamp_us)?;
            let mut at_us = in_range("a send time", at_us)?;
            injected.shifted += u64::from(shifted);
            injected.delayed += u64::from(delayed);
            if let Some(&(_, end)) = cuts.iter().find(|(s, e)| (*s..*e).contains(&at_us)) {
                if frame.is_some() {
                    injected.lost += 1;
                    continue;
                }
                injected.held += 1;
                at_us = end;
            }
            items.push(Item {
                at_us,
                capture: index,
                frame,
                stamp_us,
            });
        }
    }
    items.sort_by_key(|item| item.at_us);
    Ok(Schedule {
        sends: pack(recording, items),
        injected,
    })
}

fn check_faults(recording: &Recording, faults: &[Fault]) -> Result<(), ReplayError> {
    let mut tracks: BTreeSet<String> = recording.cameras().into_iter().collect();
    if recording.has_state() {
        tracks.insert(STATE_TRACK.to_owned());
    }
    for f in faults {
        let spec = format!("{f:?}");
        if let Some(track) = f.track() {
            if track != ALL_TRACKS && !tracks.contains(track) {
                return Err(fault(
                    &spec,
                    format!("the recording has no track {track:?}; it has {tracks:?}"),
                ));
            }
        }
        if let Fault::Cut { at, .. } = f {
            if *at >= recording.captures.len() {
                return Err(fault(
                    &spec,
                    format!(
                        "the recording has {} captures, none at {at}",
                        recording.captures.len()
                    ),
                ));
            }
        }
    }
    Ok(())
}

fn applies_to(f: &Fault, track: &str, index: usize) -> bool {
    match f {
        Fault::Delay {
            track: t, window, ..
        }
        | Fault::Drop {
            track: t, window, ..
        }
        | Fault::Shift {
            track: t, window, ..
        } => (t == ALL_TRACKS || t == track) && window.contains(index),
        Fault::Cut { .. } => false,
    }
}

/// `value` as an `i64`, or [`ReplayError::Range`] naming `what` it is.
fn in_range(what: &'static str, value: i128) -> Result<i64, ReplayError> {
    i64::try_from(value).map_err(|_| ReplayError::Range { what, value })
}

/// Packs items sorted by send time into sends: those due at the same
/// instant together, until a camera or the state would come twice.
fn pack(recording: &Recording, items: Vec<Item>) -> Vec<ScheduledSend> {
    let mut sends: Vec<ScheduledSend> = Vec::new();
    for item in items {
        let fits = sends.last().is_some_and(|send| {
            send.at_us == item.at_us
                && match item.frame {
                    None => send.state.is_none(),
                    Some(j) => {
                        let track = &recording.captures[item.capture].frames[j].track;
                        !send
                            .frames
                            .iter()
                            .any(|f| &recording.captures[f.capture].frames[f.frame].track == track)
                    }
                }
        });
        if !fits {
            sends.push(ScheduledSend {
                at_us: item.at_us,
                frames: Vec::new(),
                state: None,
            });
        }
        let send = sends.last_mut().expect("a send was just pushed");
        match item.frame {
            None => {
                send.state = Some(ScheduledState {
                    capture: item.capture,
                    stamp_us: item.stamp_us,
                })
            }
            Some(frame) => send.frames.push(ScheduledFrame {
                capture: item.capture,
                frame,
                stamp_us: item.stamp_us,
            }),
        }
    }
    sends
}

/// What a replay sent.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ReplayReport {
    /// Captures in the recording.
    pub captures: usize,
    /// Captures sent: one per [`ScheduledSend`].
    pub sends: u64,
    /// Frames handed to the robot's encoders.
    pub frames_sent: u64,
    /// States the data channel took.
    pub states_sent: u64,
    /// Sends whose state the data channel refused; their frames still left.
    pub send_errors: u64,
    /// The most a send left after its time, in microseconds.
    pub max_lag_us: i64,
    /// What the faults did.
    pub injected: Injected,
}

/// Sends the [`Schedule`] of `recording`, each send at its time on `clock`,
/// through `send`, and returns what was sent.
///
/// Starts at once. Stamps keep their distance from the recording's first
/// one, moved onto `clock` so that the first capture is stamped as the
/// replay starts; a stamp shifted before that is moved later as a whole with
/// the others, as far as it takes to stay at zero or above. Each send is one
/// [`Capture`], stamped with its state's stamp, each frame with its own, and
/// handed to `send` with the [`ScheduledSend`] it came from. Reads each frame
/// file as it is sent. Blocks the calling thread until the last send left.
///
/// # Errors
///
/// [`ReplayError::Range`], before anything is sent, when a stamp moved onto
/// `clock`, or a send's time on it, does not fit in an `i64`;
/// [`ReplayError::Io`] when a frame file cannot be read,
/// [`ReplayError::Capture`] for a frame whose file does not match its size,
/// and [`ReplayError::Send`] when `send` refuses a capture because the robot
/// is not connected or did not publish one of its cameras. A state the data
/// channel refused is counted in [`ReplayReport::send_errors`] instead, and
/// the replay goes on.
pub fn play<F>(
    recording: &Recording,
    schedule: &Schedule,
    clock: &Clock,
    mut send: F,
) -> Result<ReplayReport, ReplayError>
where
    F: FnMut(&ScheduledSend, Capture) -> Result<(), SendError>,
{
    let start_us = clock.now_us();
    let stamp_base = check_bases(schedule, start_us)?;
    let mut report = ReplayReport {
        captures: recording.captures.len(),
        injected: schedule.injected,
        ..ReplayReport::default()
    };
    for scheduled in &schedule.sends {
        let capture = build_capture(recording, scheduled, stamp_base)?;
        // `check_bases` saw that every send's time fits.
        let due_us = start_us + scheduled.at_us;
        let wait_us = due_us - clock.now_us();
        if wait_us > 0 {
            thread::sleep(Duration::from_micros(wait_us as u64));
        }
        report.max_lag_us = report.max_lag_us.max(clock.now_us() - due_us);
        let frames = scheduled.frames.len() as u64;
        match send(scheduled, capture) {
            Ok(()) => report.states_sent += u64::from(scheduled.state.is_some()),
            Err(SendError::Core(error)) => {
                log::warn!("the data channel refused a replayed state: {error}");
                report.send_errors += 1;
            }
            Err(error) => return Err(error.into()),
        }
        report.sends += 1;
        report.frames_sent += frames;
    }
    Ok(report)
}

/// The stamp the recording's first stamp lands on, on a clock that reads
/// `start_us` as the replay starts: `start_us`, or later as far as it takes
/// to keep every stamp at zero or above. Checks that every stamp moved by it,
/// and every send's time from `start_us`, fits in an `i64`.
fn check_bases(schedule: &Schedule, start_us: i64) -> Result<i64, ReplayError> {
    let stamps = schedule.sends.iter().flat_map(|s| {
        s.frames
            .iter()
            .map(|f| f.stamp_us)
            .chain(s.state.iter().map(|st| st.stamp_us))
    });
    let (lowest, highest) = stamps.fold((0i64, 0i64), |(lo, hi), stamp| {
        (lo.min(stamp), hi.max(stamp))
    });
    let base = i128::from(start_us).max(-i128::from(lowest));
    let stamp_base = in_range("the replay's first stamp", base)?;
    in_range("a stamp moved onto the clock", base + i128::from(highest))?;
    let last_us = schedule.sends.iter().map(|s| s.at_us).max().unwrap_or(0);
    in_range(
        "a send's time on the clock",
        i128::from(start_us) + i128::from(last_us),
    )?;
    Ok(stamp_base)
}

/// Builds the capture of `scheduled`, its stamps moved by `stamp_base`; the
/// stamps fit, as [`check_bases`] saw.
fn build_capture(
    recording: &Recording,
    scheduled: &ScheduledSend,
    stamp_base: i64,
) -> Result<Capture, ReplayError> {
    let mut capture =
        Capture::at(stamp_base + scheduled.stamp_us()).expect("stamps are moved to zero or above");
    for f in &scheduled.frames {
        let frame = &recording.captures[f.capture].frames[f.frame];
        let data = std::fs::read(&frame.file).map_err(|source| ReplayError::Io {
            path: frame.file.clone(),
            source,
        })?;
        let image = Image {
            width: frame.width,
            height: frame.height,
            format: PixelFormat::Rgb8,
            data: &data,
        };
        capture.frame_at(&frame.track, image, stamp_base + f.stamp_us)?;
    }
    if let Some(state) = &scheduled.state {
        let value = recording.captures[state.capture]
            .state
            .clone()
            .expect("a state is scheduled only for a capture that has one");
        capture.state(value)?;
    }
    Ok(capture)
}

/// `intervals` as disjoint half-open intervals in start order, overlapping or
/// touching ones merged, so a held item leaves at the end of the whole cut.
fn merged(mut intervals: Vec<(i64, i64)>) -> Vec<(i64, i64)> {
    intervals.sort_unstable();
    let mut out: Vec<(i64, i64)> = Vec::with_capacity(intervals.len());
    for (start, end) in intervals {
        match out.last_mut() {
            Some(last) if start <= last.1 => last.1 = last.1.max(end),
            _ => out.push((start, end)),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const PERIOD_US: i64 = 33_000;

    /// A recording of `n` captures 33 ms apart, from 5 s, each with a frame
    /// of `scene` and of `wrist` and a state.
    fn recording(n: usize) -> Recording {
        let lines: Vec<String> = (0..n)
            .map(|i| {
                json!({
                    "capture_time_us": 5_000_000 + i as i64 * PERIOD_US,
                    "state": {"i": i},
                    "frames": {
                        "scene": {"file": format!("scene/{i}.rgb"), "width": 2, "height": 1},
                        "wrist": {"file": format!("wrist/{i}.rgb"), "width": 2, "height": 1},
                    },
                })
                .to_string()
            })
            .collect();
        Recording::parse(Path::new("/rec"), &lines.join("\n")).unwrap()
    }

    fn track_of<'a>(rec: &'a Recording, f: &ScheduledFrame) -> &'a str {
        &rec.captures[f.capture].frames[f.frame].track
    }

    /// A send as its time and its items, `(track, capture, stamp_us)`, the
    /// state last.
    type Items = (i64, Vec<(String, usize, i64)>);

    /// Every send of `schedule`.
    fn sends(rec: &Recording, schedule: &Schedule) -> Vec<Items> {
        schedule
            .sends
            .iter()
            .map(|s| {
                let mut items: Vec<_> = s
                    .frames
                    .iter()
                    .map(|f| (track_of(rec, f).to_owned(), f.capture, f.stamp_us))
                    .collect();
                if let Some(st) = &s.state {
                    items.push((STATE_TRACK.to_owned(), st.capture, st.stamp_us));
                }
                (s.at_us, items)
            })
            .collect()
    }

    #[test]
    fn a_line_is_read_with_its_frames_state_and_stamps() {
        let text = r#"
            {"capture_time_us": 100, "state": {"q": [1]}, "frames": {"scene": {"file": "s/0.rgb", "width": 4, "height": 2, "capture_time_us": 90}}}

            {"capture_time_us": 133.0, "frames": {"scene": {"file": "s/1.rgb", "width": 4, "height": 2}}}
        "#;
        let rec = Recording::parse(Path::new("/rec"), text).unwrap();
        assert_eq!(rec.captures.len(), 2);
        let first = &rec.captures[0];
        assert_eq!(first.capture_time_us, 100);
        assert_eq!(first.state, Some(json!({"q": [1]})));
        assert_eq!(
            first.frames,
            [RecordedFrame {
                track: "scene".into(),
                width: 4,
                height: 2,
                capture_time_us: 90,
                file: PathBuf::from("/rec/s/0.rgb"),
            }]
        );
        assert_eq!(rec.captures[1].capture_time_us, 133);
        assert_eq!(rec.captures[1].frames[0].capture_time_us, 133);
        assert_eq!(rec.captures[1].state, None);
        assert_eq!(rec.cameras(), ["scene"]);
        assert!(rec.has_state());
    }

    #[test]
    fn a_malformed_recording_is_refused_with_its_line() {
        for (text, line, needle) in [
            ("[1]", 1, "JSON object"),
            ("{}", 1, "capture_time_us is missing"),
            (r#"{"capture_time_us": 1.5}"#, 1, "integer"),
            (r#"{"capture_time_us": 1, "state": [1]}"#, 1, "state"),
            (
                r#"{"capture_time_us": 1, "frames": {"scene": {"file": "f", "width": 0, "height": 1}}}"#,
                1,
                "width",
            ),
            (
                r#"{"capture_time_us": 1, "frames": {"state": {"file": "f", "width": 1, "height": 1}}}"#,
                1,
                "camera",
            ),
            (
                "{\"capture_time_us\": 2}\n{\"capture_time_us\": 2}",
                2,
                "does not increase",
            ),
        ] {
            match Recording::parse(Path::new("/rec"), text) {
                Err(ReplayError::Recording {
                    line: got, message, ..
                }) => {
                    assert_eq!(got, line, "{text}");
                    assert!(message.contains(needle), "{text}: {message}");
                }
                other => panic!("{text}: expected a Recording error, got {other:?}"),
            }
        }
        assert!(matches!(
            Recording::parse(Path::new("/rec"), "\n  \n"),
            Err(ReplayError::Empty)
        ));
    }

    #[test]
    fn faults_are_read_from_their_specs() {
        assert_eq!(
            Fault::delay("wrist=250@60..120").unwrap(),
            Fault::Delay {
                track: "wrist".into(),
                delay_us: 250_000,
                window: Window {
                    from: 60,
                    to: Some(120)
                },
            }
        );
        assert_eq!(
            Fault::drop("scene=3").unwrap(),
            Fault::Drop {
                track: "scene".into(),
                every: 3,
                window: Window::default(),
            }
        );
        assert_eq!(
            Fault::shift("*=-20000@200").unwrap(),
            Fault::Shift {
                track: "*".into(),
                shift_us: -20_000_000,
                window: Window {
                    from: 200,
                    to: None
                },
            }
        );
        assert_eq!(
            Fault::shift("state=0.5").unwrap(),
            Fault::Shift {
                track: "state".into(),
                shift_us: 500,
                window: Window::default(),
            }
        );
        assert_eq!(
            Fault::cut("150:800").unwrap(),
            Fault::Cut {
                at: 150,
                duration_us: 800_000
            }
        );
        for bad in [
            Fault::delay("wrist"),
            Fault::delay("=5"),
            Fault::delay("wrist=-5"),
            Fault::delay("wrist=5@10..10"),
            Fault::delay("wrist=5@x"),
            Fault::drop("wrist=0"),
            Fault::drop("wrist=1.5"),
            Fault::shift("wrist=soon"),
            Fault::cut("150"),
            Fault::cut("150:0"),
            Fault::cut("-1:10"),
        ] {
            assert!(matches!(bad, Err(ReplayError::Fault { .. })), "{bad:?}");
        }
    }

    #[test]
    fn without_faults_each_capture_leaves_at_its_original_rate_and_stamps() {
        let rec = recording(3);
        let schedule = schedule(&rec, &[]).unwrap();
        assert_eq!(schedule.injected, Injected::default());
        let got = sends(&rec, &schedule);
        assert_eq!(got.len(), 3);
        for (i, (at_us, items)) in got.iter().enumerate() {
            let t = i as i64 * PERIOD_US;
            assert_eq!(*at_us, t);
            assert_eq!(
                items,
                &[
                    ("scene".to_string(), i, t),
                    ("wrist".to_string(), i, t),
                    ("state".to_string(), i, t),
                ]
            );
        }
    }

    #[test]
    fn a_delayed_track_leaves_later_with_its_own_stamps() {
        let rec = recording(4);
        let delay = Fault::delay("wrist=66@1..3").unwrap();
        let schedule = schedule(&rec, &[delay]).unwrap();
        assert_eq!(schedule.injected.delayed, 2);
        let wrist: Vec<(i64, usize, i64)> = schedule
            .sends
            .iter()
            .flat_map(|s| {
                s.frames
                    .iter()
                    .filter(|f| track_of(&rec, f) == "wrist")
                    .map(move |f| (s.at_us, f.capture, f.stamp_us))
            })
            .collect();
        assert_eq!(
            wrist,
            [
                (0, 0, 0),
                (3 * PERIOD_US, 1, PERIOD_US),
                (3 * PERIOD_US, 3, 3 * PERIOD_US),
                (4 * PERIOD_US, 2, 2 * PERIOD_US),
            ]
        );
        // Capture 1's delayed wrist frame is due with capture 3's: they leave
        // in two sends, never two frames of a camera in one.
        for s in &schedule.sends {
            let mut tracks: Vec<_> = s.frames.iter().map(|f| track_of(&rec, f)).collect();
            tracks.sort_unstable();
            tracks.dedup();
            assert_eq!(tracks.len(), s.frames.len());
        }
        let due_together = schedule
            .sends
            .iter()
            .filter(|s| s.at_us == 3 * PERIOD_US)
            .count();
        assert_eq!(due_together, 2);
    }

    #[test]
    fn a_drop_skips_the_last_of_each_run_counted_from_the_window() {
        let rec = recording(8);
        let schedule = schedule(&rec, &[Fault::drop("scene=3@1").unwrap()]).unwrap();
        let scene: Vec<usize> = schedule
            .sends
            .iter()
            .flat_map(|s| s.frames.iter())
            .filter(|f| track_of(&rec, f) == "scene")
            .map(|f| f.capture)
            .collect();
        assert_eq!(scene, [0, 1, 2, 4, 5, 7]);
        assert_eq!(schedule.injected.dropped, 2);

        let every = schedule_all(&rec, "state=1@2..4");
        assert_eq!(every.injected.dropped, 2);
        let states: Vec<usize> = every
            .sends
            .iter()
            .filter_map(|s| s.state.as_ref().map(|st| st.capture))
            .collect();
        assert_eq!(states, [0, 1, 4, 5, 6, 7]);
    }

    #[test]
    fn a_drop_counts_only_the_captures_that_hold_the_track() {
        // `scene` is in captures 0, 2 and 4 only; `wrist` in every one.
        let lines: Vec<String> = (0..5)
            .map(|i| {
                let mut frames = serde_json::Map::new();
                if i % 2 == 0 {
                    frames.insert(
                        "scene".into(),
                        json!({"file": format!("scene/{i}.rgb"), "width": 2, "height": 1}),
                    );
                }
                frames.insert(
                    "wrist".into(),
                    json!({"file": format!("wrist/{i}.rgb"), "width": 2, "height": 1}),
                );
                json!({"capture_time_us": i * PERIOD_US, "frames": frames}).to_string()
            })
            .collect();
        let rec = Recording::parse(Path::new("/rec"), &lines.join("\n")).unwrap();
        let kept = |schedule: &Schedule, track: &str| -> Vec<usize> {
            schedule
                .sends
                .iter()
                .flat_map(|s| s.frames.iter())
                .filter(|f| track_of(&rec, f) == track)
                .map(|f| f.capture)
                .collect()
        };

        let scene = schedule_all(&rec, "scene=2");
        assert_eq!(kept(&scene, "scene"), [0, 4], "the second scene frame goes");
        assert_eq!(scene.injected.dropped, 1);

        // Every track is counted on its own: the second of each goes.
        let all = schedule_all(&rec, "*=2");
        assert_eq!(kept(&all, "scene"), [0, 4]);
        assert_eq!(kept(&all, "wrist"), [0, 2, 4]);
        assert_eq!(all.injected.dropped, 3);
    }

    fn schedule_all(rec: &Recording, drop: &str) -> Schedule {
        schedule(rec, &[Fault::drop(drop).unwrap()]).unwrap()
    }

    #[test]
    fn a_shift_moves_the_stamps_and_not_the_send_time() {
        let rec = recording(3);
        let faults = [
            Fault::shift("scene=-4").unwrap(),
            Fault::shift("*=-20000@2").unwrap(),
        ];
        let schedule = schedule(&rec, &faults).unwrap();
        assert_eq!(schedule.injected.shifted, 3 + 2);
        let got = sends(&rec, &schedule);
        assert_eq!(got[0].0, 0);
        assert_eq!(
            got[0].1,
            [
                ("scene".to_string(), 0, -4_000),
                ("wrist".to_string(), 0, 0),
                ("state".to_string(), 0, 0),
            ]
        );
        let t = 2 * PERIOD_US;
        assert_eq!(got[2].0, t);
        assert_eq!(
            got[2].1,
            [
                ("scene".to_string(), 2, t - 4_000 - 20_000_000),
                ("wrist".to_string(), 2, t - 20_000_000),
                ("state".to_string(), 2, t - 20_000_000),
            ]
        );
    }

    #[test]
    fn a_cut_loses_the_frames_due_and_holds_the_states_until_it_ends() {
        let rec = recording(6);
        // Down from capture 1 for 60 ms: captures 1 and 2 are due meanwhile.
        let schedule = schedule(&rec, &[Fault::cut("1:60").unwrap()]).unwrap();
        assert_eq!(schedule.injected.lost, 4);
        assert_eq!(schedule.injected.held, 2);
        let end = PERIOD_US + 60_000;
        let got = sends(&rec, &schedule);
        let at: Vec<i64> = got.iter().map(|(at, _)| *at).collect();
        assert_eq!(
            at,
            [0, end, end, 3 * PERIOD_US, 4 * PERIOD_US, 5 * PERIOD_US]
        );
        assert_eq!(got[1].1, [("state".to_string(), 1, PERIOD_US)]);
        assert_eq!(got[2].1, [("state".to_string(), 2, 2 * PERIOD_US)]);
        assert_eq!(got[3].1.len(), 3, "the link is back for capture 3");
    }

    #[test]
    fn overlapping_cuts_hold_the_states_until_the_last_one_ends() {
        let rec = recording(6);
        // Down from capture 1 (33-93 ms) and from capture 2 (66-126 ms).
        let cuts = [Fault::cut("1:60").unwrap(), Fault::cut("2:60").unwrap()];
        let schedule = schedule(&rec, &cuts).unwrap();
        let end = 2 * PERIOD_US + 60_000;
        let got = sends(&rec, &schedule);
        let held: Vec<i64> = got
            .iter()
            .filter(|(_, items)| items.iter().all(|(track, _, _)| track == "state"))
            .map(|(at, _)| *at)
            .collect();
        assert_eq!(held, [end, end, end], "captures 1, 2 and 3 are held");
        assert!(got.iter().all(|(at, _)| *at <= PERIOD_US || *at >= end));
    }

    /// A recording of one capture per stamp, each with a 1x1 `scene` frame
    /// stamped as `frames` says and a state, so a frame's stamp can lie far
    /// from its capture's.
    fn stamped(captures: &[(i64, i64)]) -> Recording {
        let lines: Vec<String> = captures
            .iter()
            .enumerate()
            .map(|(i, (capture, frame))| {
                json!({
                    "capture_time_us": capture,
                    "state": {"i": i},
                    "frames": {"scene": {"file": format!("scene/{i}.rgb"), "width": 1, "height": 1,
                                         "capture_time_us": frame}},
                })
                .to_string()
            })
            .collect();
        Recording::parse(Path::new("/rec"), &lines.join("\n")).unwrap()
    }

    fn range_error(result: Result<Schedule, ReplayError>) -> &'static str {
        match result {
            Err(ReplayError::Range { what, .. }) => what,
            other => panic!("expected a Range error, got {other:?}"),
        }
    }

    #[test]
    fn a_recording_or_fault_past_the_i64_range_is_refused_rather_than_wrapped() {
        let (min, max) = (i64::MIN, i64::MAX);
        // From the lowest stamp to the highest: the second capture's send
        // time does not fit.
        let wide = stamped(&[(min, min), (max, max)]);
        assert_eq!(range_error(schedule(&wide, &[])), "a send time");
        // A frame stamped far below or above its capture.
        let below = stamped(&[(1, min)]);
        assert_eq!(range_error(schedule(&below, &[])), "a stamp");
        let above = stamped(&[(0, max - 5)]);
        assert!(schedule(&above, &[]).is_ok());
        let shift = Fault::shift("scene=1").unwrap();
        assert_eq!(range_error(schedule(&above, &[shift])), "a stamp");
        let shift_back = Fault::shift("scene=-1").unwrap();
        let low = stamped(&[(0, min + 5)]);
        assert_eq!(range_error(schedule(&low, &[shift_back])), "a stamp");
        // A delay or a cut past the last send time that fits.
        let late = stamped(&[(0, 0), (max - 5, max - 5)]);
        assert!(schedule(&late, &[]).is_ok());
        let delay = Fault::delay("*=1@1").unwrap();
        assert_eq!(range_error(schedule(&late, &[delay])), "a send time");
        let cut = Fault::cut("1:1").unwrap();
        assert_eq!(range_error(schedule(&late, &[cut])), "a cut's end");
    }

    #[test]
    fn play_refuses_stamps_or_times_it_cannot_move_onto_the_clock_before_sending() {
        let refused = |rec: &Recording, schedule: &Schedule| {
            let mut calls = 0;
            let result = play(rec, schedule, &Clock::new(), |_, _| {
                calls += 1;
                Ok(())
            });
            assert_eq!(calls, 0, "nothing is sent");
            match result {
                Err(ReplayError::Range { what, .. }) => what,
                other => panic!("expected a Range error, got {other:?}"),
            }
        };
        let unfaulted = |rec: Recording| {
            let schedule = schedule(&rec, &[]).unwrap();
            refused(&rec, &schedule)
        };
        // The lowest stamp is i64::MIN: lifting it to zero does not fit.
        assert_eq!(
            unfaulted(stamped(&[(0, i64::MIN)])),
            "the replay's first stamp"
        );
        // Lifting the lowest stamp to zero takes the highest past the end.
        assert_eq!(
            unfaulted(stamped(&[
                (0, -4_000_000_000_000_000_000),
                (1, 6_000_000_000_000_000_000)
            ])),
            "a stamp moved onto the clock"
        );
        // A send due further from now than the clock reaches, its stamps
        // low enough to fit.
        let rec = stamped(&[(0, 0)]);
        let far = Schedule {
            sends: vec![ScheduledSend {
                at_us: i64::MAX,
                frames: Vec::new(),
                state: Some(ScheduledState {
                    capture: 0,
                    stamp_us: 0,
                }),
            }],
            injected: Injected::default(),
        };
        assert_eq!(refused(&rec, &far), "a send's time on the clock");
    }

    #[test]
    fn the_last_capture_of_a_send_is_its_newest_item() {
        let rec = recording(4);
        // Capture 0's wrist frame is due with capture 3's items.
        let delay = Fault::delay("wrist=99@0..1").unwrap();
        let schedule = schedule(&rec, &[delay]).unwrap();
        let mixed = schedule
            .sends
            .iter()
            .find(|s| {
                s.frames.iter().any(|f| f.capture == 0) && s.frames.iter().any(|f| f.capture == 3)
            })
            .expect("a send holds capture 0's delayed frame and capture 3's items");
        assert_eq!(mixed.first_capture(), 0);
        assert_eq!(mixed.last_capture(), 3);
    }

    #[test]
    fn merged_joins_overlapping_and_touching_intervals() {
        assert_eq!(
            merged(vec![(66, 126), (33, 93), (200, 210), (126, 130)]),
            [(33, 130), (200, 210)]
        );
    }

    #[test]
    fn a_fault_on_a_track_or_capture_the_recording_lacks_is_refused() {
        let rec = recording(3);
        for f in [Fault::drop("elbow=1").unwrap(), Fault::cut("3:10").unwrap()] {
            assert!(
                matches!(
                    schedule(&rec, std::slice::from_ref(&f)),
                    Err(ReplayError::Fault { .. })
                ),
                "{f:?}"
            );
        }
        let no_state = Recording::parse(
            Path::new("/rec"),
            r#"{"capture_time_us": 1, "frames": {"scene": {"file": "f", "width": 1, "height": 1}}}"#,
        )
        .unwrap();
        assert!(schedule(&no_state, &[Fault::delay("state=5").unwrap()]).is_err());
        assert!(schedule(&no_state, &[Fault::delay("*=5").unwrap()]).is_ok());
    }

    /// A recording of `n` captures `period_us` apart in a fresh directory,
    /// with a 2x1 frame of `scene` and a state each; frame `i` is all `i`.
    fn recording_on_disk(name: &str, n: usize, period_us: i64) -> (PathBuf, Recording) {
        let dir = std::env::temp_dir().join(format!(
            "reactor-robot-replay-{name}-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("scene")).unwrap();
        let mut lines = Vec::new();
        for i in 0..n {
            std::fs::write(dir.join(format!("scene/{i}.rgb")), [i as u8; 6]).unwrap();
            lines.push(
                json!({
                    "capture_time_us": 700 + i as i64 * period_us,
                    "state": {"i": i},
                    "frames": {"scene": {"file": format!("scene/{i}.rgb"), "width": 2, "height": 1}},
                })
                .to_string(),
            );
        }
        std::fs::write(dir.join(CAPTURES_FILE), lines.join("\n")).unwrap();
        let rec = Recording::load(&dir).unwrap();
        (dir, rec)
    }

    #[test]
    fn play_sends_each_capture_at_its_time_with_its_stamps_moved_onto_the_clock() {
        let period_us = 5_000;
        let (dir, rec) = recording_on_disk("play", 4, period_us);
        let faults = [Fault::shift("state=-1@2").unwrap()];
        let schedule = schedule(&rec, &faults).unwrap();
        let clock = Clock::new();
        let mut sent: Vec<(i64, Capture)> = Vec::new();
        let before = clock.now_us();
        let report = play(&rec, &schedule, &clock, |_, capture| {
            sent.push((clock.now_us(), capture));
            Ok(())
        })
        .unwrap();
        let _ = std::fs::remove_dir_all(&dir);

        assert_eq!(report.captures, 4);
        assert_eq!(report.sends, 4);
        assert_eq!(report.frames_sent, 4);
        assert_eq!(report.states_sent, 4);
        assert_eq!(report.send_errors, 0);
        assert_eq!(report.injected.shifted, 2);
        let base = sent[0].1.capture_time_us();
        assert!(base >= before);
        for (i, (at, capture)) in sent.iter().enumerate() {
            let rel = i as i64 * period_us;
            assert!(*at >= base + rel, "capture {i} left before its time");
            let state_shift = if i >= 2 { -1_000 } else { 0 };
            assert_eq!(capture.capture_time_us(), base + rel + state_shift);
            assert_eq!(capture.captured_state(), Some(&json!({"i": i})));
            let frame = &capture.frames()[0];
            assert_eq!(frame.track, "scene");
            assert_eq!(frame.capture_time_us, base + rel);
            assert_eq!(frame.data, vec![i as u8; 6]);
        }
    }

    #[test]
    fn play_moves_stamps_shifted_below_zero_up_as_a_whole() {
        let (dir, rec) = recording_on_disk("below-zero", 2, 1_000);
        let far_back = Fault::shift("*=-3600000@1").unwrap();
        let schedule = schedule(&rec, &[far_back]).unwrap();
        let mut stamps = Vec::new();
        play(&rec, &schedule, &Clock::new(), |_, capture| {
            stamps.push(capture.capture_time_us());
            Ok(())
        })
        .unwrap();
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(stamps[1], 0, "the lowest stamp lands on zero");
        assert_eq!(stamps[0], 3_600_000_000 - 1_000);
    }

    #[test]
    fn play_stops_when_the_robot_is_not_connected() {
        let (dir, rec) = recording_on_disk("not-connected", 3, 1_000);
        let schedule = schedule(&rec, &[]).unwrap();
        let mut calls = 0;
        let result = play(&rec, &schedule, &Clock::new(), |_, _| {
            calls += 1;
            Err(SendError::NotConnected)
        });
        let _ = std::fs::remove_dir_all(&dir);
        assert!(matches!(
            result,
            Err(ReplayError::Send(SendError::NotConnected))
        ));
        assert_eq!(calls, 1);
    }

    #[test]
    fn load_refuses_a_frame_file_of_the_wrong_size() {
        let (dir, _) = recording_on_disk("frame-size", 2, 1_000);
        std::fs::write(dir.join("scene/1.rgb"), [0u8; 5]).unwrap();
        let result = Recording::load(&dir);
        let _ = std::fs::remove_dir_all(&dir);
        match result {
            Err(ReplayError::FrameSize {
                size,
                width,
                height,
                ..
            }) => {
                assert_eq!((size, width, height), (5, 2, 1));
            }
            other => panic!("expected FrameSize, got {other:?}"),
        }
    }
}
