//! Whether playback is halted, and which chunk may play after it: only one
//! computed from a capture taken since the resume, as one computed before
//! answers a robot that may have been moved.
//!
//! The playback ([`Playback`](crate::Playback)) and the holds
//! ([`Holds`](crate::Holds)) each follow a [`Halt`], so a hold ends with the
//! chunk that plays.

use crate::actions::Actions;

/// Whether a chunk may play, on a time it is told.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct Halt {
    halted: bool,
    /// Since the resume, until a chunk of a later capture came: the time of
    /// the resume.
    resumed_us: Option<i64>,
}

impl Halt {
    /// No chunk may play from now on.
    pub fn halt(&mut self) {
        self.halted = true;
    }

    /// A chunk whose capture was taken at `now_us` or later may play again.
    /// Changes nothing, and returns false, when it was not halted.
    pub fn resume(&mut self, now_us: i64) -> bool {
        if !self.halted {
            return false;
        }
        self.halted = false;
        self.resumed_us = Some(now_us);
        true
    }

    /// Whether no chunk may play until [`Halt::resume`].
    pub fn is_halted(&self) -> bool {
        self.halted
    }

    /// Whether `actions` may play. The first that may since the resume ends
    /// the wait: the chunks after it are judged by their step alone.
    pub fn admits(&mut self, actions: &Actions) -> bool {
        let admitted = !self.halted
            && self
                .resumed_us
                .is_none_or(|resumed_us| actions.capture_time_us >= resumed_us);
        if admitted {
            self.resumed_us = None;
        }
        admitted
    }
}
