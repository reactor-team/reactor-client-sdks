//! A push source: the camera's driver pushes frames, and each capture takes
//! the newest.
//!
//! Many camera drivers deliver frames on a callback of their own, at their
//! own rate, rather than on a call the robot makes. A [`PushSource`] sits
//! between the two: the driver calls [`PushSource::push`] with each frame and
//! its stamp, from whatever thread it delivers on, and the source keeps only
//! the newest frame. At each tick of the managed loop, the camera's reader
//! ([`PushSource::reader`]) takes that frame for the capture:
//!
//! * **The newest, once.** A frame pushed over one no capture took replaces
//!   it, counted in [`PushStats::overwritten`]. A frame a capture took is
//!   gone from the source: the next capture never sends it again, and has
//!   no frame of that camera unless the driver pushed a newer one.
//! * **Only while fresh.** A frame older than [`PushSource::max_age_ms`] when
//!   a capture reads it, by the robot's [`Clock`], is not sent: it is thrown
//!   away and the read counts as a miss, in [`PushStats::stale`]. A read with
//!   no frame waiting is a miss as well, in [`PushStats::empty`].
//! * **Its own stamp.** A frame keeps the stamp it was pushed with, which the
//!   capture sends as the frame's `capture_time_us` in place of the tick's
//!   ([`CameraFrame::capture_time_us`]). Pass the instant the frame was
//!   exposed, on the robot's clock: [`Clock::now_us`] as the driver delivers
//!   it, or a hardware stamp converted with [`Clock::from_system_ns`].
//! * **Forward only.** A push whose stamp is not newer than the newest
//!   pushed before is refused with [`PushError::NotNewer`], counted in
//!   [`PushStats::refused`], so a frame a capture already took never comes
//!   back as the newest.
//!
//! A miss leaves that camera out of the tick's capture; the tick still sends
//! what the other readers gave it.
//!
//! [`Clock`]: crate::Clock
//! [`Clock::now_us`]: crate::Clock::now_us
//! [`Clock::from_system_ns`]: crate::Clock::from_system_ns
//! [`CameraFrame::capture_time_us`]: crate::CameraFrame::capture_time_us

use std::sync::{Arc, Mutex, MutexGuard};

use crate::capture::{Image, PixelFormat};
use crate::clock::Clock;
use crate::run::CameraFrame;

/// The age past which a pushed frame is stale, unless the source sets its
/// own with [`PushSource::max_age_ms`]: 100 ms, three periods of a 30 Hz
/// loop.
pub const DEFAULT_PUSH_MAX_AGE_MS: u64 = 100;

/// Why a [`PushSource`] refused a frame. A refused frame leaves the source as
/// it was, and is counted in [`PushStats::refused`].
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum PushError {
    /// The image has a zero width or height.
    #[error("pushed frame is empty ({width}x{height})")]
    EmptyImage {
        /// Width in pixels.
        width: u32,
        /// Height in pixels.
        height: u32,
    },
    /// The buffer does not hold `width * height * bytes_per_pixel` bytes.
    #[error("pushed frame has {actual} bytes; {width}x{height} {format:?} needs {expected}")]
    WrongBufferSize {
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
    /// The stamp is negative; the robot's clock never is.
    #[error("pushed frame has a negative capture_time_us ({capture_time_us})")]
    NegativeStamp {
        /// The stamp that was pushed.
        capture_time_us: i64,
    },
    /// The stamp is later than the robot clock's reading: nothing is captured
    /// after it is read. Taken, such a frame would pass as fresh, and every
    /// valid frame after it would be refused until the clock caught up.
    #[error("pushed frame's capture_time_us ({capture_time_us}) is later than the robot clock ({now_us})")]
    FutureStamp {
        /// The stamp that was pushed.
        capture_time_us: i64,
        /// The robot clock's reading when it was pushed.
        now_us: i64,
    },
    /// The stamp is not newer than the newest pushed before.
    #[error(
        "pushed frame's capture_time_us ({capture_time_us}) is not newer than the newest pushed ({newest_us})"
    )]
    NotNewer {
        /// The stamp that was pushed.
        capture_time_us: i64,
        /// The newest stamp pushed before.
        newest_us: i64,
    },
}

/// What a [`PushSource`] did so far.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PushStats {
    /// Frames the source kept as its newest.
    pub pushed: u64,
    /// Frames the source refused: see [`PushError`].
    pub refused: u64,
    /// Frames replaced by a newer one before any capture took them.
    pub overwritten: u64,
    /// Frames a capture took.
    pub taken: u64,
    /// Reads with no frame waiting: none was pushed since the last one taken.
    pub empty: u64,
    /// Reads whose frame was older than the source's maximum age; the frame
    /// was thrown away.
    pub stale: u64,
}

impl PushStats {
    /// Reads that gave the capture no frame: [`empty`](Self::empty) plus
    /// [`stale`](Self::stale).
    pub fn misses(&self) -> u64 {
        self.empty + self.stale
    }
}

#[derive(Default)]
struct Slot {
    /// The newest frame no capture took yet, with its stamp set.
    frame: Option<CameraFrame>,
    /// The newest stamp pushed, taken or not.
    newest_us: Option<i64>,
    stats: PushStats,
}

/// A camera source the driver pushes frames into; each capture takes the
/// newest, once, while it is fresh. See the [module](self).
///
/// Cloning it gives another handle on the same source: the driver keeps one
/// to push, and the robot's reader another.
#[derive(Clone)]
pub struct PushSource {
    slot: Arc<Mutex<Slot>>,
    max_age_us: i64,
    clock: Clock,
}

/// A [`PushSource`] with no frame yet, whose frames are stale past
/// [`DEFAULT_PUSH_MAX_AGE_MS`].
pub fn push() -> PushSource {
    PushSource::new()
}

impl Default for PushSource {
    fn default() -> Self {
        Self::new()
    }
}

impl PushSource {
    /// A source with no frame yet, whose frames are stale past
    /// [`DEFAULT_PUSH_MAX_AGE_MS`].
    pub fn new() -> Self {
        Self {
            slot: Arc::new(Mutex::new(Slot::default())),
            max_age_us: ms_to_us(DEFAULT_PUSH_MAX_AGE_MS),
            clock: Clock::new(),
        }
    }

    /// The same source, whose frames are stale once older than `max_age_ms`
    /// when a capture reads them. Zero takes only a frame stamped at or after
    /// the read, which a driver stamping on [`Clock::now_us`] rarely is.
    ///
    /// Set it before handing out clones: each clone keeps the age it was
    /// cloned with, while sharing the frames.
    ///
    /// [`Clock::now_us`]: crate::Clock::now_us
    pub fn max_age_ms(mut self, max_age_ms: u64) -> Self {
        self.max_age_us = ms_to_us(max_age_ms);
        self
    }

    /// The age past which a frame is stale, in milliseconds.
    pub fn max_age(&self) -> u64 {
        u64::try_from(self.max_age_us / 1_000).unwrap_or(0)
    }

    /// Keeps `image`, stamped `capture_time_us` on the robot's clock, as the
    /// source's newest frame, replacing one no capture took.
    ///
    /// Copies `image.data` once; the caller's buffer may be reused as soon as
    /// this returns. Never blocks on a capture: a read holds the source only
    /// to take the frame.
    ///
    /// # Errors
    ///
    /// [`PushError::EmptyImage`] for a zero width or height,
    /// [`PushError::WrongBufferSize`] when the buffer does not match the
    /// dimensions and format, [`PushError::NegativeStamp`] for a stamp below
    /// zero, [`PushError::FutureStamp`] for a stamp later than the robot
    /// clock's reading, and [`PushError::NotNewer`] for a stamp not newer than
    /// the newest pushed before. The source is left as it was.
    pub fn push(&self, image: Image<'_>, capture_time_us: i64) -> Result<(), PushError> {
        let checked = check(&image, capture_time_us);
        self.store(checked, capture_time_us, || CameraFrame {
            width: image.width,
            height: image.height,
            format: image.format,
            data: image.data.to_vec(),
            capture_time_us: Some(capture_time_us),
        })
    }

    /// [`push`](Self::push) for a frame the caller owns, kept without a
    /// copy: for a source that converts each frame into a buffer of its own.
    #[cfg_attr(
        not(all(target_os = "linux", target_pointer_width = "64")),
        allow(dead_code, reason = "only the Linux V4L2 source pushes owned frames")
    )]
    pub(crate) fn push_owned(
        &self,
        width: u32,
        height: u32,
        format: PixelFormat,
        data: Vec<u8>,
        capture_time_us: i64,
    ) -> Result<(), PushError> {
        let checked = check(
            &Image {
                width,
                height,
                format,
                data: &data,
            },
            capture_time_us,
        );
        self.store(checked, capture_time_us, move || CameraFrame {
            width,
            height,
            format,
            data,
            capture_time_us: Some(capture_time_us),
        })
    }

    /// Keeps the frame `frame` makes as the newest, once `checked` and the
    /// stamp passed, or counts it refused.
    fn store(
        &self,
        checked: Result<(), PushError>,
        capture_time_us: i64,
        frame: impl FnOnce() -> CameraFrame,
    ) -> Result<(), PushError> {
        let mut slot = self.lock();
        if let Err(error) = checked {
            slot.stats.refused += 1;
            return Err(error);
        }
        let now_us = self.clock.now_us();
        if capture_time_us > now_us {
            slot.stats.refused += 1;
            return Err(PushError::FutureStamp {
                capture_time_us,
                now_us,
            });
        }
        if let Some(newest_us) = slot.newest_us.filter(|n| capture_time_us <= *n) {
            slot.stats.refused += 1;
            return Err(PushError::NotNewer {
                capture_time_us,
                newest_us,
            });
        }
        if slot.frame.replace(frame()).is_some() {
            slot.stats.overwritten += 1;
        }
        slot.newest_us = Some(capture_time_us);
        slot.stats.pushed += 1;
        Ok(())
    }

    /// Takes the newest frame for a capture, now: `None`, counted as a miss,
    /// when no frame was pushed since the last one taken, or when it is older
    /// than [`max_age`](Self::max_age), which throws it away.
    ///
    /// The frame carries its pushed stamp as
    /// [`CameraFrame::capture_time_us`].
    pub fn take(&self) -> Option<CameraFrame> {
        let mut slot = self.lock();
        let Some(frame) = slot.frame.take() else {
            slot.stats.empty += 1;
            return None;
        };
        let stamp = frame.capture_time_us.unwrap_or_default();
        let age_us = self.clock.now_us().saturating_sub(stamp);
        if age_us > self.max_age_us {
            slot.stats.stale += 1;
            return None;
        }
        slot.stats.taken += 1;
        Some(frame)
    }

    /// The camera reader of this source, for [`Robot::camera`] or
    /// [`Readers::camera`]: each read is a [`take`](Self::take).
    ///
    /// [`Robot::camera`]: crate::Robot::camera
    /// [`Readers::camera`]: crate::Readers::camera
    pub fn reader(&self) -> impl FnMut() -> Option<CameraFrame> + Send + 'static {
        let source = self.clone();
        move || source.take()
    }

    /// What the source did so far.
    pub fn stats(&self) -> PushStats {
        self.lock().stats
    }

    /// The source's lock, which no code under it can panic while holding;
    /// taken all the same if one did.
    fn lock(&self) -> MutexGuard<'_, Slot> {
        self.slot
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

fn ms_to_us(ms: u64) -> i64 {
    i64::try_from(ms.saturating_mul(1_000)).unwrap_or(i64::MAX)
}

/// Checks a pushed image and its stamp, as a [`Capture`](crate::Capture)
/// would.
fn check(image: &Image<'_>, capture_time_us: i64) -> Result<(), PushError> {
    if image.width == 0 || image.height == 0 {
        return Err(PushError::EmptyImage {
            width: image.width,
            height: image.height,
        });
    }
    let expected = (image.width as usize)
        .saturating_mul(image.height as usize)
        .saturating_mul(image.format.bytes_per_pixel());
    if image.data.len() != expected {
        return Err(PushError::WrongBufferSize {
            width: image.width,
            height: image.height,
            format: image.format,
            expected,
            actual: image.data.len(),
        });
    }
    if capture_time_us < 0 {
        return Err(PushError::NegativeStamp { capture_time_us });
    }
    Ok(())
}

#[cfg(test)]
mod owned_tests {
    use super::*;

    #[test]
    fn a_frame_pushed_owned_is_kept_without_a_copy() {
        let source = PushSource::new();
        let data = vec![7u8; 2 * 2 * 3];
        let pointer = data.as_ptr();
        source
            .push_owned(2, 2, PixelFormat::Rgb8, data, Clock::new().now_us())
            .unwrap();
        let frame = source.take().expect("the frame waits");
        assert_eq!(frame.data.as_ptr(), pointer);
        assert!(matches!(
            source.push_owned(
                2,
                2,
                PixelFormat::Rgb8,
                vec![0; 3],
                Clock::new().now_us() + 1
            ),
            Err(PushError::WrongBufferSize { .. })
        ));
    }
}
