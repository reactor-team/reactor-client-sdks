//! The stamp of each frame of a camera's view, matched by arrival order.
//!
//! A frame the model emits on a camera's view carries no `capture_time_us`:
//! output frames have no stamp of their own. Instead, every `actions` and
//! `robot_status` message lists, per camera, how many frames the session
//! emitted on its view (`view_emitted`) and the stamps of the newest of them,
//! oldest first (`view_stamps`). The last stamp listed is that of the view's
//! frame number `view_emitted - 1`, counting from 0, so overlapping lists from
//! different messages line up by that number.
//!
//! An operator that joins mid-session receives the view's frames from some
//! number on, the *offset*: its `r`-th frame, counting from 0, is the view's
//! frame number `r + offset`. [`ViewMatcher`] bounds the offset from both
//! sides with each message, `received` being the frames received when the
//! message arrives:
//!
//! * from above, by every message: no more frames can have arrived than were
//!   emitted, so `offset <= view_emitted - received`;
//! * from below, by `actions`: the frame of the observation the step ran on,
//!   the newest listed with the observation's stamp, arrived before the
//!   actions did, so its number is below `offset + received`.
//!
//! The offset taken is the lower bound, once an `actions` gave one, and the
//! upper bound until then. It only moves up, when a newer bound forces it (as
//! it does once frames are lost on the way), never down, so the stamps handed
//! out keep increasing. Taken from the lower bound, a frame's stamp is off by
//! at most the frames emitted while the step ran that had already arrived.
//!
//! A frame waits until a message covers its number, and is then handed out
//! with its stamp, in arrival order.

use std::collections::{BTreeMap, VecDeque};

use serde_json::Value;

use crate::actions::{as_integer, ACTIONS};

/// The message a model sends about its session's input, with the view stamps.
pub const ROBOT_STATUS: &str = "robot_status";

/// How many frames of one view wait for a message that covers them. When one
/// more arrives, the oldest waiting is dropped.
pub const MAX_HELD_FRAMES: usize = 64;

/// The most bytes of frames a view's [`ViewMatcher`] holds for an
/// [`Operator`](crate::Operator) while they wait for a message: past it, the
/// oldest is dropped, as past [`MAX_HELD_FRAMES`]. About fifteen 1080p BGRA
/// frames.
pub const MAX_HELD_BYTES: usize = 128 * 1024 * 1024;

/// How many of the newest stamps of one view are kept, by frame number. A
/// frame whose number is older than all of them is handed out without a
/// stamp.
const MAX_KNOWN_STAMPS: u64 = 256;

/// The frames emitted on one camera's view, as one message lists them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EmittedStamps {
    /// Frames emitted on the view in the session.
    pub emitted: u64,
    /// The stamps of the newest of them, oldest first; `None` for a frame
    /// that had no stamp. The last is that of frame number `emitted - 1`.
    pub stamps: Vec<Option<i64>>,
}

/// The view stamps one `actions` or `robot_status` message carries.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ViewStampsMessage {
    /// The stamps of each camera's view, by camera name.
    pub views: BTreeMap<String, EmittedStamps>,
    /// For `actions`, the stamp of the capture the step observed; `None` for
    /// `robot_status`.
    pub observation_us: Option<i64>,
}

impl ViewStampsMessage {
    /// Reads the view stamps of a model message, `{"type": ..., "data": {...}}`.
    ///
    /// Returns `None` for a message that is neither `actions` nor
    /// `robot_status`, or that lists no view stamps, as from a model with no
    /// views.
    ///
    /// # Errors
    ///
    /// A description of the fault when `view_emitted` or `view_stamps` is not
    /// what the model sends: counts that are not integers of zero or more,
    /// stamps that are not integers or null, a camera in one and not the
    /// other, more stamps than frames emitted, or an `actions` with no
    /// integer `capture_time_us`.
    pub fn parse(message: &Value) -> Option<Result<ViewStampsMessage, String>> {
        let kind = message.get("type").and_then(Value::as_str)?;
        if kind != ACTIONS && kind != ROBOT_STATUS {
            return None;
        }
        let data = message.get("data")?;
        let emitted = data.get("view_emitted").filter(|v| !v.is_null())?;
        let stamps = data.get("view_stamps").filter(|v| !v.is_null());
        Some(parse_views(kind, data, emitted, stamps))
    }
}

fn parse_views(
    kind: &str,
    data: &Value,
    emitted: &Value,
    stamps: Option<&Value>,
) -> Result<ViewStampsMessage, String> {
    let emitted = emitted
        .as_object()
        .ok_or_else(|| format!("{kind}: view_emitted must be an object, got {emitted}"))?;
    let stamps = match stamps {
        Some(Value::Object(stamps)) => stamps,
        Some(other) => {
            return Err(format!(
                "{kind}: view_stamps must be an object, got {other}"
            ))
        }
        None => return Err(format!("{kind}: view_stamps is missing")),
    };
    let mut views = BTreeMap::new();
    for (camera, count) in emitted {
        let count = as_integer(count)
            .and_then(|n| u64::try_from(n).ok())
            .ok_or_else(|| {
                format!("{kind}: view_emitted[{camera:?}] must be an integer of zero or more, got {count}")
            })?;
        let listed = stamps
            .get(camera)
            .and_then(Value::as_array)
            .ok_or_else(|| format!("{kind}: view_stamps[{camera:?}] must be a list"))?;
        let listed = listed
            .iter()
            .map(|s| match s {
                Value::Null => Ok(None),
                s => as_integer(s).map(Some).ok_or_else(|| {
                    format!("{kind}: view_stamps[{camera:?}] holds {s}, not an integer or null")
                }),
            })
            .collect::<Result<Vec<_>, _>>()?;
        if listed.len() as u64 > count {
            return Err(format!(
                "{kind}: view_stamps[{camera:?}] lists {} stamps of {count} frames emitted",
                listed.len()
            ));
        }
        views.insert(
            camera.clone(),
            EmittedStamps {
                emitted: count,
                stamps: listed,
            },
        );
    }
    if let Some(camera) = stamps.keys().find(|c| !emitted.contains_key(*c)) {
        return Err(format!(
            "{kind}: view_stamps lists {camera:?}, which view_emitted does not"
        ));
    }
    let observation_us =
        if kind == ACTIONS {
            let stamp = data.get("capture_time_us").unwrap_or(&Value::Null);
            Some(as_integer(stamp).ok_or_else(|| {
                format!("{kind}: capture_time_us must be an integer, got {stamp}")
            })?)
        } else {
            None
        };
    Ok(ViewStampsMessage {
        views,
        observation_us,
    })
}

/// Gives each frame received on one camera's view the stamp of the frame the
/// model emitted, by the order the frames arrive in.
///
/// Fed every frame the view delivers, with [`ViewMatcher::frame`], and the
/// view's entry of every message, with [`ViewMatcher::stamps`], in the order
/// they arrive. Both return the frames now matched, in arrival order, each
/// with its stamp. `F` is the frame, carried through untouched.
#[derive(Debug)]
pub struct ViewMatcher<F> {
    /// Frames received since the matcher started.
    received: u64,
    /// The view's number of the first frame received; `None` until a message
    /// bounds it.
    offset: Option<u64>,
    /// The highest lower bound on the offset any `actions` gave.
    lower: Option<u64>,
    /// Frames emitted on the view, as the newest message counted them.
    emitted: u64,
    /// The stamps known, by the view's frame number.
    known: BTreeMap<u64, Option<i64>>,
    /// The frames no message covers yet, oldest first, each with its own
    /// number in arrival order and its size in bytes.
    held: VecDeque<(u64, F, usize)>,
    /// The bytes `held` holds.
    held_bytes: usize,
    /// The most bytes `held` may hold, and how a frame's are counted.
    max_bytes: usize,
    bytes_of: fn(&F) -> usize,
    /// Frames dropped from a full `held`.
    dropped: u64,
}

impl<F> Default for ViewMatcher<F> {
    fn default() -> Self {
        Self {
            received: 0,
            offset: None,
            lower: None,
            emitted: 0,
            known: BTreeMap::new(),
            held: VecDeque::new(),
            held_bytes: 0,
            max_bytes: usize::MAX,
            bytes_of: |_| 0,
            dropped: 0,
        }
    }
}

impl<F> ViewMatcher<F> {
    /// A matcher that has received no frame and no message.
    pub fn new() -> Self {
        Self::default()
    }

    /// A matcher that also holds at most `max_bytes` of frames while they
    /// wait, each counted by `bytes_of`: past it, the oldest is dropped, but
    /// the newest frame is always held.
    pub fn with_byte_budget(max_bytes: usize, bytes_of: fn(&F) -> usize) -> Self {
        Self {
            max_bytes,
            bytes_of,
            ..Self::default()
        }
    }

    /// Frames dropped while waiting for a message that covers them, because
    /// [`MAX_HELD_FRAMES`], or the byte budget, were already waiting or the
    /// session started over.
    pub fn dropped(&self) -> u64 {
        self.dropped
    }

    /// Notes a frame of the view, and returns the frames now matched.
    pub fn frame(&mut self, frame: F) -> Vec<(F, Option<i64>)> {
        let bytes = (self.bytes_of)(&frame);
        self.held.push_back((self.received, frame, bytes));
        self.held_bytes += bytes;
        self.received += 1;
        while self.held.len() > MAX_HELD_FRAMES
            || (self.held_bytes > self.max_bytes && self.held.len() > 1)
        {
            let (_, _, dropped) = self.held.pop_front().expect("more than one frame held");
            self.held_bytes -= dropped;
            self.dropped += 1;
        }
        self.release()
    }

    /// Notes the view's stamps as a message lists them, and returns the
    /// frames now matched.
    ///
    /// `observation_us` is the stamp of the capture an `actions` message's
    /// step observed, `None` for any other message. A count below the one
    /// before means the session started over: the frames waiting are dropped
    /// and matching starts again from this message.
    pub fn stamps(
        &mut self,
        view: &EmittedStamps,
        observation_us: Option<i64>,
    ) -> Vec<(F, Option<i64>)> {
        if view.emitted < self.emitted {
            self.dropped += self.held.len() as u64;
            *self = Self {
                dropped: self.dropped,
                max_bytes: self.max_bytes,
                bytes_of: self.bytes_of,
                ..Self::default()
            };
        }
        self.emitted = view.emitted;
        let first = view.emitted - view.stamps.len() as u64;
        for (i, stamp) in view.stamps.iter().enumerate() {
            self.known.insert(first + i as u64, *stamp);
        }
        let oldest = view.emitted.saturating_sub(MAX_KNOWN_STAMPS);
        self.known = self.known.split_off(&oldest);

        let upper = view.emitted.saturating_sub(self.received);
        if let Some(observed) = observation_us {
            let newest = view.stamps.iter().rposition(|s| *s == Some(observed));
            if let Some(i) = newest {
                let bound = (first + i as u64 + 1).saturating_sub(self.received);
                self.lower = Some(self.lower.map_or(bound, |l| l.max(bound)));
            }
        }
        let target = self.lower.unwrap_or(upper);
        self.offset = Some(self.offset.map_or(target, |o| o.max(target)));
        self.release()
    }

    /// Hands out, oldest first, the frames whose number a message covers.
    fn release(&mut self) -> Vec<(F, Option<i64>)> {
        let Some(offset) = self.offset else {
            return Vec::new();
        };
        let mut matched = Vec::new();
        while let Some((index, _, _)) = self.held.front() {
            let number = index + offset;
            if number >= self.emitted {
                break;
            }
            let (_, frame, bytes) = self.held.pop_front().expect("a frame was in front");
            self.held_bytes -= bytes;
            matched.push((frame, self.known.get(&number).copied().flatten()));
        }
        matched
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// The view's stamps as the model lists them when it emitted `emitted`
    /// frames, frame `n` stamped `1000 * n`, listing the newest `listed`.
    fn view(emitted: u64, listed: u64) -> EmittedStamps {
        EmittedStamps {
            emitted,
            stamps: (emitted - listed..emitted)
                .map(|n| Some(1000 * n as i64))
                .collect(),
        }
    }

    fn stamps_of(matched: Vec<(u32, Option<i64>)>) -> Vec<Option<i64>> {
        matched.into_iter().map(|(_, s)| s).collect()
    }

    #[test]
    fn frames_past_the_byte_budget_drop_the_oldest_and_keep_the_newest() {
        let mut m: ViewMatcher<u32> = ViewMatcher::with_byte_budget(10, |_| 4);
        for f in 0..4 {
            assert!(m.frame(f).is_empty());
        }
        // 16 bytes held, 10 allowed: frames 0 and 1 went, 2 and 3 wait.
        assert_eq!(m.dropped(), 2);
        let mut big: ViewMatcher<u32> = ViewMatcher::with_byte_budget(10, |_| 64);
        big.frame(0);
        big.frame(1);
        assert_eq!(big.dropped(), 1, "the newest is held even past the budget");
    }

    #[test]
    fn frames_wait_until_a_message_covers_them() {
        let mut m = ViewMatcher::new();
        assert!(m.frame(0).is_empty());
        assert!(m.frame(1).is_empty());
        // Joined after 10 frames; the two received are 10 and 11.
        let matched = m.stamps(&view(12, 4), None);
        assert_eq!(matched, [(0, Some(10_000)), (1, Some(11_000))]);
        // The next frame waits for a message that counts it.
        assert!(m.frame(2).is_empty());
        assert_eq!(m.stamps(&view(13, 4), None), [(2, Some(12_000))]);
    }

    #[test]
    fn frames_in_flight_wait_for_the_message_that_lists_them() {
        let mut m = ViewMatcher::new();
        m.frame(0);
        // Frames 10 and 11 emitted, only 10 arrived: the upper bound puts the
        // one received at 11.
        assert_eq!(stamps_of(m.stamps(&view(12, 4), None)), [Some(11_000)]);
        // The next frame is past what the message counted.
        assert!(m.frame(1).is_empty());
        assert_eq!(stamps_of(m.stamps(&view(13, 4), None)), [Some(12_000)]);
    }

    #[test]
    fn actions_set_the_offset_from_the_frame_of_their_observation() {
        let mut m = ViewMatcher::new();
        // Frames 10, 11 and 12 received; 13 and 14 emitted while the step on
        // frame 11's capture ran, and still on the way.
        for f in 0..3 {
            m.frame(f);
        }
        let matched = m.stamps(&view(15, 8), Some(11_000));
        // The observation's frame arrived: offset is at least 11 - 3 + 1 = 9.
        assert_eq!(
            stamps_of(matched),
            [Some(9_000), Some(10_000), Some(11_000)]
        );
        // The low end holds while no bound forces it up: the next frames are
        // 12 to 14, which the message already counted.
        for (f, stamp) in [(3, 12_000), (4, 13_000), (5, 14_000)] {
            assert_eq!(stamps_of(m.frame(f)), [Some(stamp)]);
        }
        assert!(m.frame(6).is_empty());
        assert_eq!(stamps_of(m.stamps(&view(16, 8), None)), [Some(15_000)]);
    }

    #[test]
    fn a_lost_frame_moves_the_offset_up_once_actions_force_it() {
        let mut m = ViewMatcher::new();
        m.frame(0);
        assert_eq!(stamps_of(m.stamps(&view(1, 1), Some(0))), [Some(0)]);
        // Frame 1 is lost on the way; frames 2 and 3 arrive.
        m.frame(1);
        m.frame(2);
        // An actions on frame 3's capture: three frames received, so the
        // offset is at least 3 - 3 + 1 = 1.
        let matched = m.stamps(&view(4, 4), Some(3_000));
        assert_eq!(stamps_of(matched), [Some(2_000), Some(3_000)]);
    }

    #[test]
    fn the_offset_never_moves_down_so_stamps_keep_increasing() {
        let mut m = ViewMatcher::new();
        m.frame(0);
        // No actions yet: the upper bound, 10.
        assert_eq!(stamps_of(m.stamps(&view(11, 4), None)), [Some(10_000)]);
        // A later actions bounds it lower; the offset stays.
        m.frame(1);
        assert_eq!(
            stamps_of(m.stamps(&view(12, 4), Some(8_000))),
            [Some(11_000)]
        );
    }

    #[test]
    fn a_frame_older_than_every_stamp_known_or_emitted_unstamped_has_none() {
        let mut m = ViewMatcher::new();
        m.frame(0);
        m.frame(1);
        let unstamped = EmittedStamps {
            emitted: 2,
            stamps: vec![None, Some(1_000)],
        };
        assert_eq!(stamps_of(m.stamps(&unstamped, None)), [None, Some(1_000)]);

        let mut m = ViewMatcher::new();
        m.frame(0);
        assert_eq!(stamps_of(m.stamps(&view(1, 1), Some(0))), [Some(0)]);
        // Frame 1 is covered only once 99 more were emitted, past the list.
        m.frame(1);
        assert_eq!(stamps_of(m.stamps(&view(100, 4), None)), [None]);
    }

    #[test]
    fn a_full_hold_drops_its_oldest_frame() {
        let mut m = ViewMatcher::new();
        for f in 0..(MAX_HELD_FRAMES as u32 + 2) {
            assert!(m.frame(f).is_empty());
        }
        assert_eq!(m.dropped(), 2);
        let matched = m.stamps(&view(200, 100), None);
        assert_eq!(matched.len(), MAX_HELD_FRAMES);
        assert_eq!(matched[0].0, 2);
    }

    #[test]
    fn a_count_that_goes_back_starts_matching_over() {
        let mut m = ViewMatcher::new();
        m.frame(0);
        m.stamps(&view(50, 4), None);
        m.frame(1);
        assert_eq!(m.stamps(&view(2, 2), None), []);
        assert_eq!(m.dropped(), 1);
        m.frame(2);
        assert_eq!(stamps_of(m.stamps(&view(3, 3), None)), [Some(2_000)]);
    }

    #[test]
    fn parse_reads_actions_and_robot_status() {
        let actions = json!({"type": "actions", "data": {
            "step": 3, "capture_time_us": 2000.0,
            "view_emitted": {"scene": 3.0},
            "view_stamps": {"scene": [1000, null, 3000.0]},
        }});
        let parsed = ViewStampsMessage::parse(&actions).unwrap().unwrap();
        assert_eq!(parsed.observation_us, Some(2000));
        assert_eq!(
            parsed.views["scene"],
            EmittedStamps {
                emitted: 3,
                stamps: vec![Some(1000), None, Some(3000)],
            }
        );

        let status = json!({"type": "robot_status", "data": {
            "view_emitted": {"scene": 0}, "view_stamps": {"scene": []},
        }});
        let parsed = ViewStampsMessage::parse(&status).unwrap().unwrap();
        assert_eq!(parsed.observation_us, None);
        assert_eq!(parsed.views["scene"].emitted, 0);
    }

    #[test]
    fn parse_ignores_other_messages_and_those_without_view_stamps() {
        for message in [
            json!({"type": "actions_failed", "data": {"view_emitted": {}}}),
            json!({"type": "actions", "data": {"capture_time_us": 1}}),
            json!({"type": "robot_status", "data": {"view_emitted": null}}),
        ] {
            assert!(ViewStampsMessage::parse(&message).is_none(), "{message}");
        }
    }

    #[test]
    fn parse_refuses_what_the_model_never_sends() {
        for data in [
            json!({"view_emitted": [], "view_stamps": {}}),
            json!({"view_emitted": {"scene": 1}}),
            json!({"view_emitted": {"scene": -1}, "view_stamps": {"scene": []}}),
            json!({"view_emitted": {"scene": 1}, "view_stamps": {"scene": ["a"]}}),
            json!({"view_emitted": {"scene": 1}, "view_stamps": {"scene": [1, 2]}}),
            json!({"view_emitted": {"scene": 1}, "view_stamps": {}}),
            json!({"view_emitted": {}, "view_stamps": {"scene": []}}),
        ] {
            let message = json!({"type": "robot_status", "data": data});
            assert!(
                matches!(ViewStampsMessage::parse(&message), Some(Err(_))),
                "{message}"
            );
        }
        let no_stamp = json!({"type": "actions", "data": {
            "view_emitted": {}, "view_stamps": {}, "capture_time_us": 1.5,
        }});
        assert!(matches!(ViewStampsMessage::parse(&no_stamp), Some(Err(_))));
    }
}
