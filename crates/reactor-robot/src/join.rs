//! Joining a step's actions to the frames of the capture it observed.
//!
//! Every `actions` message names the stamp of the capture its step observed,
//! `capture_time_us`. An operator that watches a camera's view receives that
//! capture's frame on the view, with the stamp its frame metadata carries,
//! before or after the actions: the video track is slower than the data
//! channel, so with a fast policy the actions often come first, and the
//! operator holds them until each view has shown that frame or a later one.
//! [`FrameRing`] keeps the recent
//! stamped frames of one view, and [`join`] looks the observation's stamp up
//! in the ring of every watched camera:
//!
//! * a frame with exactly that stamp is the observation's frame of that camera;
//! * a frame that never arrived, was lost on the way, arrived without a stamp,
//!   or was pushed out of the ring as too old leaves its camera out of the
//!   frames and lists it as missing.
//!
//! The ring keeps frames by stamp, on the robot's clock: a frame more than the
//! ring's window older than the newest one in it is dropped, so the ring
//! covers the last [`DEFAULT_FRAME_WINDOW_US`] of captures by default, and
//! never more than [`MAX_RING_FRAMES`] frames.

use std::collections::{BTreeMap, VecDeque};

use crate::actions::Actions;
use crate::operator::ViewFrame;

/// How far back, in microseconds of capture time, a [`FrameRing`] keeps
/// frames by default: two seconds.
pub const DEFAULT_FRAME_WINDOW_US: i64 = 2_000_000;

/// The most frames one [`FrameRing`] holds, whatever its window. When one more
/// arrives, the oldest is dropped.
pub const MAX_RING_FRAMES: usize = 256;

/// The recent stamped frames of one camera's view, ordered by stamp.
///
/// `F` is the frame, carried through untouched.
#[derive(Debug, Clone)]
pub struct FrameRing<F> {
    window_us: i64,
    /// Oldest stamp first; no two frames share a stamp.
    frames: VecDeque<(i64, F)>,
}

impl<F> FrameRing<F> {
    /// An empty ring that keeps frames up to `window_us` microseconds older
    /// than its newest one. A window below zero keeps only the newest stamp.
    pub fn new(window_us: i64) -> Self {
        Self {
            window_us: window_us.max(0),
            frames: VecDeque::new(),
        }
    }

    /// The number of frames held.
    pub fn len(&self) -> usize {
        self.frames.len()
    }

    /// Whether the ring holds no frame.
    pub fn is_empty(&self) -> bool {
        self.frames.is_empty()
    }

    /// Adds the frame stamped `capture_time_us`.
    ///
    /// A frame with the stamp of one already held replaces it. A frame older
    /// than the window allows is not kept; one newer than every other drops
    /// those the window no longer covers.
    pub fn push(&mut self, capture_time_us: i64, frame: F) {
        let at = self.frames.partition_point(|(s, _)| *s < capture_time_us);
        match self.frames.get_mut(at) {
            Some((s, held)) if *s == capture_time_us => *held = frame,
            _ => self.frames.insert(at, (capture_time_us, frame)),
        }
        let newest = self.frames.back().map_or(capture_time_us, |(s, _)| *s);
        let oldest = newest.saturating_sub(self.window_us);
        while self.frames.front().is_some_and(|(s, _)| *s < oldest) {
            self.frames.pop_front();
        }
        while self.frames.len() > MAX_RING_FRAMES {
            self.frames.pop_front();
        }
    }

    /// The frame stamped exactly `capture_time_us`, if the ring holds it.
    pub fn get(&self, capture_time_us: i64) -> Option<&F> {
        let at = self.frames.partition_point(|(s, _)| *s < capture_time_us);
        match self.frames.get(at) {
            Some((s, frame)) if *s == capture_time_us => Some(frame),
            _ => None,
        }
    }

    /// Drops every frame.
    pub fn clear(&mut self) {
        self.frames.clear();
    }
}

impl<F> Default for FrameRing<F> {
    fn default() -> Self {
        Self::new(DEFAULT_FRAME_WINDOW_US)
    }
}

/// The frames of the capture stamped `capture_time_us`, out of the ring of
/// each camera in `rings`: the frames found, by camera, and the cameras with
/// none, by name.
pub fn join<'a, F, I>(capture_time_us: i64, rings: I) -> (BTreeMap<String, F>, Vec<String>)
where
    F: Clone + 'a,
    I: IntoIterator<Item = (&'a str, &'a FrameRing<F>)>,
{
    let mut frames = BTreeMap::new();
    let mut missing = Vec::new();
    for (camera, ring) in rings {
        match ring.get(capture_time_us) {
            Some(frame) => {
                frames.insert(camera.to_string(), frame.clone());
            }
            None => missing.push(camera.to_string()),
        }
    }
    missing.sort();
    missing.dedup();
    (frames, missing)
}

/// A step's actions, as an operator receives them: joined to the frames of
/// the capture the step observed.
#[derive(Debug, Clone, PartialEq)]
pub struct JoinedActions {
    /// The actions, as the model sent them.
    pub actions: Actions,
    /// The frame of each watched camera stamped with the observation's
    /// `capture_time_us`, by camera name.
    pub frames: BTreeMap<String, ViewFrame>,
    /// The watched cameras with no frame of the observation, by name: its
    /// frame never arrived, was lost, came without a stamp, or was too old to
    /// still be held. Empty when every watched camera has its frame.
    pub missing: Vec<String>,
}

#[cfg(test)]
mod tests {
    use super::*;

    const S: i64 = 1_000_000;

    fn ring(stamps: &[i64]) -> FrameRing<i64> {
        let mut ring = FrameRing::default();
        for &s in stamps {
            ring.push(s, s);
        }
        ring
    }

    fn stamps(ring: &FrameRing<i64>) -> Vec<i64> {
        ring.frames.iter().map(|(s, _)| *s).collect()
    }

    #[test]
    fn a_frame_with_the_observations_stamp_is_found() {
        let scene = ring(&[10, 20, 30]);
        let wrist = ring(&[20]);
        let (frames, missing) = join(20, [("scene", &scene), ("wrist", &wrist)]);
        assert_eq!(
            frames,
            BTreeMap::from([("scene".into(), 20), ("wrist".into(), 20)])
        );
        assert!(missing.is_empty());
    }

    #[test]
    fn a_frame_pushed_out_as_too_old_is_missing() {
        // The frame of 0 s was held until a frame 2.5 s newer arrived.
        let mut scene = ring(&[0, S]);
        assert_eq!(join(0, [("scene", &scene)]).0.get("scene"), Some(&0));
        scene.push(5 * S / 2, 5 * S / 2);
        assert_eq!(stamps(&scene), [S, 5 * S / 2]);
        let (frames, missing) = join(0, [("scene", &scene)]);
        assert!(frames.is_empty());
        assert_eq!(missing, ["scene"]);
    }

    #[test]
    fn a_frame_that_never_arrived_is_missing_and_the_others_still_join() {
        // The scene frame of 20 was lost on the way; the wrist never got one.
        let scene = ring(&[10, 30]);
        let wrist = ring(&[]);
        let elbow = ring(&[20]);
        let (frames, missing) = join(
            20,
            [("wrist", &wrist), ("scene", &scene), ("elbow", &elbow)],
        );
        assert_eq!(frames, BTreeMap::from([("elbow".into(), 20)]));
        assert_eq!(missing, ["scene", "wrist"]);
    }

    #[test]
    fn nothing_watched_joins_nothing_and_misses_nothing() {
        let rings: [(&str, &FrameRing<i64>); 0] = [];
        assert_eq!(join(20, rings), (BTreeMap::new(), Vec::new()));
    }

    #[test]
    fn the_window_is_kept_by_stamp_and_includes_its_edge() {
        let ring = ring(&[0, S, 2 * S]);
        assert_eq!(stamps(&ring), [0, S, 2 * S]);
        let mut ring = ring;
        ring.push(2 * S + 1, 0);
        assert_eq!(stamps(&ring), [S, 2 * S, 2 * S + 1]);
    }

    #[test]
    fn a_frame_older_than_the_window_is_not_kept_and_one_out_of_order_is_placed() {
        let mut ring = ring(&[3 * S]);
        ring.push(0, 0);
        assert_eq!(stamps(&ring), [3 * S]);
        ring.push(2 * S, 2 * S);
        assert_eq!(stamps(&ring), [2 * S, 3 * S]);
        assert_eq!(ring.get(2 * S), Some(&(2 * S)));
    }

    #[test]
    fn a_repeated_stamp_replaces_the_frame_held() {
        let mut ring = FrameRing::new(S);
        ring.push(10, 1);
        ring.push(10, 2);
        assert_eq!(ring.len(), 1);
        assert_eq!(ring.get(10), Some(&2));
    }

    #[test]
    fn a_full_ring_drops_its_oldest_frame() {
        let mut ring = FrameRing::new(i64::MAX);
        for s in 0..(MAX_RING_FRAMES as i64 + 3) {
            ring.push(s, s);
        }
        assert_eq!(ring.len(), MAX_RING_FRAMES);
        assert_eq!(ring.get(2), None);
        assert_eq!(ring.get(3), Some(&3));
    }

    #[test]
    fn clear_drops_every_frame() {
        let mut ring = ring(&[1, 2]);
        ring.clear();
        assert!(ring.is_empty());
        assert_eq!(ring.get(1), None);
    }
}
