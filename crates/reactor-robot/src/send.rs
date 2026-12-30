//! Sending a [`Capture`](crate::Capture) in streamed mode: frames to the
//! encoders, state to the data channel, one stamp on both.
//!
//! Each frame goes to its camera's encoder with the capture's stamp as the
//! frame's own capture time — the field the runtime reads `capture_time_us`
//! from — and never inside the frame's metadata. The state goes on the data
//! channel as the `observe` message, with the same stamp, so the model pairs it
//! with the frames exactly. How the message carries it depends on the model
//! ([`StateLayout`]).
//!
//! Sending never blocks the robot's loop. In front of each camera's encoder
//! sits a queue of [`FRAME_QUEUE_DEPTH`] frames, drained by a thread of its
//! own. When an encoder falls behind and its queue is full, the oldest frame
//! waiting is dropped and counted: a policy wants the newest observation, not
//! a backlog of old ones.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;

use reactor_core::data::encode_notification;
use reactor_core::error::CoreError;
use reactor_core::messaging::build_command_payload;
use reactor_core::reactor::Reactor;
use reactor_core::SharedPeer;
use serde_json::{json, Value};

use crate::capture::{CapturedFrame, PixelFormat};

/// Frames each camera holds in front of its encoder. A frame sent while the
/// queue is full pushes the oldest one out.
pub const FRAME_QUEUE_DEPTH: usize = 2;

/// The data-channel message a capture's state is sent as.
pub const OBSERVE: &str = "observe";

/// How a model's `observe` command takes the state of a capture, read from the
/// model's schema as the robot connects. The model refuses the other layout.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum StateLayout {
    /// `{capture_time_us, state: {...}}`: one JSON object, whose keys the
    /// model does not declare.
    #[default]
    Object,
    /// `{capture_time_us, <field>, ...}`: each key of the state is a parameter
    /// of its own, for a model that declares the fields of its state.
    Fields,
}

impl StateLayout {
    /// The layout `openapi`, a model's schema, declares for `observe`. A
    /// declared field may be named `state`, but only the undeclared state is an
    /// object.
    pub fn of(openapi: &Value) -> StateLayout {
        let parameters = &openapi["paths"]["/events/observe"]["post"]["requestBody"]["content"]
            ["application/json"]["schema"]["properties"];
        if parameters.is_object() && parameters["state"]["type"] != "object" {
            StateLayout::Fields
        } else {
            StateLayout::Object
        }
    }

    /// The data of the `observe` command that carries `state`, stamped
    /// `capture_time_us`.
    pub(crate) fn data(self, capture_time_us: i64, state: Value) -> Value {
        match (self, state) {
            (StateLayout::Fields, Value::Object(mut fields)) => {
                fields.insert("capture_time_us".into(), capture_time_us.into());
                Value::Object(fields)
            }
            (_, state) => json!({"capture_time_us": capture_time_us, "state": state}),
        }
    }
}

/// Why [`Robot::send`](crate::Robot::send) refused a capture.
#[derive(Debug, thiserror::Error)]
pub enum SendError {
    /// The robot is not connected, or its session is not ready.
    #[error("the robot is not connected")]
    NotConnected,
    /// The capture holds a frame for a camera the robot did not publish.
    /// Nothing of the capture was sent.
    #[error("the robot did not publish camera {camera:?}; its cameras are {published:?}")]
    UnknownCamera {
        /// The track of the frame.
        camera: String,
        /// The cameras the robot published.
        published: Vec<String>,
    },
    /// The capture holds a state, but the robot's `joined` did not list
    /// `observe`, so its role may not send one. Nothing of the capture was
    /// sent.
    #[error("role {role:?} may not send observe; it may send {allowed:?}")]
    ObserveNotAllowed {
        /// The role the robot joined as.
        role: String,
        /// The commands its `joined` listed.
        allowed: Vec<String>,
    },
    /// The capture holds past frames of a camera, which only a stepped robot
    /// sends. Nothing of the capture was sent.
    #[error(
        "the capture holds more than one frame of camera {camera:?}: only a stepped robot sends \
         past frames, a streamed one sends a capture per frame"
    )]
    PastFrames {
        /// The track of the frames.
        camera: String,
    },
    /// The data channel refused the `observe` message, or it was too large.
    /// None of the capture's frames was queued.
    #[error(transparent)]
    Core(#[from] CoreError),
}

/// What one camera's queue has done since the robot connected.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CameraSendStats {
    /// The camera track.
    pub camera: String,
    /// Frames handed to the encoder.
    pub sent: u64,
    /// Frames pushed out of a full queue before reaching the encoder.
    pub dropped: u64,
}

/// A frame ready for a camera's encoder.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EncoderFrame<'a> {
    /// The camera track.
    pub track: &'a str,
    /// Width in pixels.
    pub width: u32,
    /// Height in pixels.
    pub height: u32,
    /// BGRA pixels, `width * height * 4` bytes.
    pub bgra: &'a [u8],
    /// The frame's own capture time, microseconds on the robot's clock.
    pub capture_time_us: i64,
}

/// Where the queues hand their frames: the encoders of the camera tracks.
///
/// [`FrameSink::push`] runs on the camera's own thread and may take as long
/// as the encoder needs; the robot's loop never waits for it.
pub trait FrameSink: Send + Sync + 'static {
    /// Hands one frame to its track's encoder.
    fn push(&self, frame: EncoderFrame<'_>);
}

impl FrameSink for Reactor {
    fn push(&self, frame: EncoderFrame<'_>) {
        // The stamp travels as the frame's capture time; the metadata stays
        // empty.
        self.push_video_frame_with_metadata_at(
            frame.track,
            frame.bgra,
            frame.width,
            frame.height,
            &[],
            frame.capture_time_us,
        );
    }
}

/// The core client, for the frames of one of its connections only: once a
/// newer connection began, a frame of this one is dropped instead of reaching
/// the new session. A push already handed to the transport finishes before
/// the next connection starts ([`Reactor::push_video_frame_of`]).
pub(crate) struct ConnectionSink {
    reactor: Arc<Reactor>,
    connection: u64,
}

impl ConnectionSink {
    /// A sink for `reactor`'s current connection.
    pub(crate) fn current(reactor: &Arc<Reactor>) -> Arc<dyn FrameSink> {
        Arc::new(ConnectionSink {
            reactor: Arc::clone(reactor),
            connection: reactor.push_begin(),
        })
    }
}

impl FrameSink for ConnectionSink {
    fn push(&self, frame: EncoderFrame<'_>) {
        let pushed = self.reactor.push_video_frame_of(
            self.connection,
            frame.track,
            frame.bgra,
            frame.width,
            frame.height,
            &[],
            frame.capture_time_us,
        );
        if !pushed {
            log::debug!(
                "dropped a frame of {} from a connection that ended",
                frame.track
            );
        }
    }
}

/// The queues of a connected robot's cameras, one thread each.
///
/// Dropping it closes the queues: frames still waiting are discarded, and
/// each thread ends once the frame it is pushing, if any, is through.
pub struct FrameQueues {
    cameras: Vec<CameraQueue>,
}

struct CameraQueue {
    camera: String,
    shared: Arc<Shared>,
}

#[derive(Default)]
struct Shared {
    queue: Mutex<Queue>,
    ready: Condvar,
    sent: AtomicU64,
    dropped: AtomicU64,
}

#[derive(Default)]
struct Queue {
    frames: VecDeque<CapturedFrame>,
    closed: bool,
}

impl FrameQueues {
    /// Starts one queue and one thread per camera, pushing into `sink`.
    ///
    /// # Panics
    ///
    /// When the operating system cannot start a thread; see
    /// [`FrameQueues::try_start`] for a caller that recovers.
    pub fn start(cameras: &[String], sink: Arc<dyn FrameSink>) -> FrameQueues {
        Self::try_start(cameras, sink).expect("failed to start a camera's send thread")
    }

    /// Starts one queue and one thread per camera, pushing into `sink`.
    ///
    /// # Errors
    ///
    /// The error of the first thread the operating system could not start.
    /// The threads already started end as the queues are dropped.
    pub fn try_start(cameras: &[String], sink: Arc<dyn FrameSink>) -> std::io::Result<FrameQueues> {
        let mut queues = FrameQueues {
            cameras: Vec::with_capacity(cameras.len()),
        };
        for camera in cameras {
            let shared = Arc::new(Shared::default());
            let worker = Arc::clone(&shared);
            let sink = Arc::clone(&sink);
            let track = camera.clone();
            thread::Builder::new()
                .name(format!("reactor-robot-{camera}"))
                .spawn(move || drain(&track, &worker, sink.as_ref()))?;
            queues.cameras.push(CameraQueue {
                camera: camera.clone(),
                shared,
            });
        }
        Ok(queues)
    }

    /// The cameras, in the order they were started.
    pub fn cameras(&self) -> Vec<String> {
        self.cameras.iter().map(|q| q.camera.clone()).collect()
    }

    /// Whether `camera` has a queue.
    pub fn has(&self, camera: &str) -> bool {
        self.queue(camera).is_some()
    }

    /// Queues `frame` for its camera's encoder, without waiting.
    ///
    /// When the queue already holds [`FRAME_QUEUE_DEPTH`] frames, the oldest
    /// is dropped and counted. A frame for a camera with no queue is
    /// discarded; check with [`FrameQueues::has`] first.
    pub fn enqueue(&self, frame: CapturedFrame) {
        let Some(queue) = self.queue(&frame.track) else {
            return;
        };
        let shared = &queue.shared;
        let mut waiting = shared.queue.lock().unwrap();
        while waiting.frames.len() >= FRAME_QUEUE_DEPTH {
            waiting.frames.pop_front();
            shared.dropped.fetch_add(1, Ordering::Relaxed);
        }
        waiting.frames.push_back(frame);
        drop(waiting);
        shared.ready.notify_one();
    }

    /// What each camera's queue has done, in the order of
    /// [`FrameQueues::cameras`].
    pub fn stats(&self) -> Vec<CameraSendStats> {
        self.cameras
            .iter()
            .map(|q| CameraSendStats {
                camera: q.camera.clone(),
                sent: q.shared.sent.load(Ordering::Relaxed),
                dropped: q.shared.dropped.load(Ordering::Relaxed),
            })
            .collect()
    }

    fn queue(&self, camera: &str) -> Option<&CameraQueue> {
        self.cameras.iter().find(|q| q.camera == camera)
    }
}

impl Drop for FrameQueues {
    fn drop(&mut self) {
        for queue in &self.cameras {
            let mut waiting = queue.shared.queue.lock().unwrap();
            waiting.closed = true;
            waiting.frames.clear();
            drop(waiting);
            queue.shared.ready.notify_one();
        }
    }
}

/// A camera's thread: hands each queued frame to the encoder, oldest first,
/// until the queue is closed.
fn drain(track: &str, shared: &Shared, sink: &dyn FrameSink) {
    let mut bgra = Vec::new();
    loop {
        let frame = {
            let mut waiting = shared.queue.lock().unwrap();
            loop {
                if waiting.closed {
                    return;
                }
                if let Some(frame) = waiting.frames.pop_front() {
                    break frame;
                }
                waiting = shared.ready.wait(waiting).unwrap();
            }
        };
        to_bgra(&frame, &mut bgra);
        sink.push(EncoderFrame {
            track,
            width: frame.width,
            height: frame.height,
            bgra: &bgra,
            capture_time_us: frame.capture_time_us,
        });
        shared.sent.fetch_add(1, Ordering::Relaxed);
    }
}

/// Converts `frame`'s pixels into `out` as opaque BGRA, the layout the
/// encoders take.
pub(crate) fn to_bgra(frame: &CapturedFrame, out: &mut Vec<u8>) {
    out.clear();
    match frame.format {
        PixelFormat::Rgb8 => {
            out.reserve(frame.data.len() / 3 * 4);
            for rgb in frame.data.chunks_exact(3) {
                out.extend_from_slice(&[rgb[2], rgb[1], rgb[0], 0xff]);
            }
        }
    }
}

/// Sends a capture's state as the `observe` message, without waiting for a
/// reply.
///
/// The message goes as a notification: the runtime keeps the state, and
/// refuses a malformed one with an error the client reports on its own.
pub(crate) fn send_observe(
    peer: &SharedPeer,
    layout: StateLayout,
    capture_time_us: i64,
    state: Value,
) -> Result<(), CoreError> {
    let payload = build_command_payload(OBSERVE, layout.data(capture_time_us, state), None)?;
    let message = encode_notification(payload);
    let max = peer.max_message_bytes();
    if message.len() > max {
        return Err(CoreError::MessageTooLarge {
            size: message.len(),
            max,
        });
    }
    peer.send_data(&message, true)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn schema(parameters: Value) -> Value {
        json!({"paths": {"/events/observe": {"post": {"requestBody": {"content": {
            "application/json": {"schema": {"type": "object", "properties": parameters}}
        }}}}}})
    }

    #[test]
    fn the_layout_is_the_one_the_schema_of_observe_declares() {
        let stamp = json!({"type": "integer"});
        let object = json!({"capture_time_us": stamp, "state": {"type": "object"}});
        assert_eq!(StateLayout::of(&schema(object)), StateLayout::Object);

        let fields = json!({"capture_time_us": stamp, "joints": {"type": "array"}});
        assert_eq!(StateLayout::of(&schema(fields)), StateLayout::Fields);

        // A declared field may be named `state`: it is never an object.
        let named = json!({"capture_time_us": stamp, "state": {"type": "array"}});
        assert_eq!(StateLayout::of(&schema(named)), StateLayout::Fields);

        for silent in [Value::Null, json!({"paths": {}})] {
            assert_eq!(StateLayout::of(&silent), StateLayout::Object);
        }
    }

    #[test]
    fn each_layout_places_the_state_and_keeps_the_captures_stamp() {
        let state = json!({"joints": [0.1], "capture_time_us": 7});
        assert_eq!(
            StateLayout::Object.data(42, state.clone()),
            json!({"capture_time_us": 42, "state": state})
        );
        assert_eq!(
            StateLayout::Fields.data(42, state),
            json!({"capture_time_us": 42, "joints": [0.1]})
        );
    }
    use std::sync::mpsc;
    use std::time::{Duration, Instant};

    fn frame(track: &str, stamp: i64) -> CapturedFrame {
        CapturedFrame {
            track: track.into(),
            width: 2,
            height: 1,
            format: PixelFormat::Rgb8,
            data: vec![1, 2, 3, 4, 5, 6],
            capture_time_us: stamp,
        }
    }

    /// An encoder that takes frames only when the test lets it.
    struct StalledEncoder {
        entered: Mutex<mpsc::Sender<i64>>,
        release: Mutex<mpsc::Receiver<()>>,
        pushed: Mutex<Vec<(String, i64, Vec<u8>)>>,
    }

    impl FrameSink for StalledEncoder {
        fn push(&self, frame: EncoderFrame<'_>) {
            let _ = self.entered.lock().unwrap().send(frame.capture_time_us);
            let _ = self.release.lock().unwrap().recv();
            self.pushed.lock().unwrap().push((
                frame.track.to_owned(),
                frame.capture_time_us,
                frame.bgra.to_vec(),
            ));
        }
    }

    fn stalled() -> (Arc<StalledEncoder>, mpsc::Receiver<i64>, mpsc::Sender<()>) {
        let (entered_tx, entered_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let encoder = Arc::new(StalledEncoder {
            entered: Mutex::new(entered_tx),
            release: Mutex::new(release_rx),
            pushed: Mutex::default(),
        });
        (encoder, entered_rx, release_tx)
    }

    fn wait_for(what: &str, done: impl Fn() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(5);
        while !done() {
            assert!(Instant::now() < deadline, "timed out waiting for {what}");
            thread::sleep(Duration::from_millis(1));
        }
    }

    #[test]
    fn a_stalled_encoder_never_blocks_enqueue_and_the_oldest_frames_are_dropped() {
        let (encoder, entered, release) = stalled();
        let queues = FrameQueues::start(&["scene".into()], encoder.clone() as Arc<dyn FrameSink>);

        // The encoder takes frame 0 and stalls on it.
        queues.enqueue(frame("scene", 0));
        assert_eq!(entered.recv_timeout(Duration::from_secs(5)), Ok(0));

        // A hundred more frames while it is stalled: none of them waits.
        let started = Instant::now();
        for stamp in 1..=100 {
            queues.enqueue(frame("scene", stamp));
        }
        assert!(
            started.elapsed() < Duration::from_secs(1),
            "enqueue waited on a stalled encoder: {:?}",
            started.elapsed()
        );
        let stats = &queues.stats()[0];
        assert_eq!(stats.dropped, 100 - FRAME_QUEUE_DEPTH as u64);
        assert_eq!(stats.sent, 0);

        // Released, the encoder gets the frame it held and then the newest
        // FRAME_QUEUE_DEPTH, oldest first.
        for _ in 0..=FRAME_QUEUE_DEPTH {
            release.send(()).unwrap();
        }
        wait_for("the queue to drain", || {
            queues.stats()[0].sent == 1 + FRAME_QUEUE_DEPTH as u64
        });
        let stamps: Vec<i64> = encoder
            .pushed
            .lock()
            .unwrap()
            .iter()
            .map(|(_, stamp, _)| *stamp)
            .collect();
        assert_eq!(stamps, [0, 99, 100]);
        assert_eq!(queues.stats()[0].dropped, 98);
    }

    #[test]
    fn one_stalled_camera_does_not_hold_back_another() {
        struct Sink {
            stalled: Arc<StalledEncoder>,
            other: Mutex<Vec<i64>>,
        }
        impl FrameSink for Sink {
            fn push(&self, frame: EncoderFrame<'_>) {
                if frame.track == "scene" {
                    self.stalled.push(frame);
                } else {
                    self.other.lock().unwrap().push(frame.capture_time_us);
                }
            }
        }
        let (encoder, entered, release) = stalled();
        let sink = Arc::new(Sink {
            stalled: encoder,
            other: Mutex::default(),
        });
        let queues = FrameQueues::start(
            &["scene".into(), "wrist".into()],
            sink.clone() as Arc<dyn FrameSink>,
        );

        queues.enqueue(frame("scene", 1));
        assert_eq!(entered.recv_timeout(Duration::from_secs(5)), Ok(1));
        for stamp in 1..=3 {
            queues.enqueue(frame("wrist", stamp));
            wait_for("the wrist frame", || {
                sink.other.lock().unwrap().len() == stamp as usize
            });
        }
        assert_eq!(*sink.other.lock().unwrap(), [1, 2, 3]);
        assert_eq!(queues.stats()[1].dropped, 0);
        release.send(()).unwrap();
    }

    #[test]
    fn frames_reach_the_encoder_as_bgra_with_their_stamp() {
        let (encoder, entered, release) = stalled();
        let queues = FrameQueues::start(&["scene".into()], encoder.clone() as Arc<dyn FrameSink>);
        release.send(()).unwrap();
        queues.enqueue(frame("scene", 42));
        assert_eq!(entered.recv_timeout(Duration::from_secs(5)), Ok(42));
        wait_for("the frame", || queues.stats()[0].sent == 1);
        assert_eq!(
            *encoder.pushed.lock().unwrap(),
            [("scene".to_string(), 42, vec![3, 2, 1, 0xff, 6, 5, 4, 0xff])]
        );
    }

    #[test]
    fn a_frame_for_a_camera_with_no_queue_is_discarded() {
        let (encoder, _entered, _release) = stalled();
        let queues = FrameQueues::start(&["scene".into()], encoder as Arc<dyn FrameSink>);
        assert!(!queues.has("wrist"));
        queues.enqueue(frame("wrist", 1));
        assert_eq!(
            queues.stats(),
            [CameraSendStats {
                camera: "scene".into(),
                sent: 0,
                dropped: 0
            }]
        );
    }

    #[test]
    fn closing_the_queues_ends_their_threads_even_behind_a_stalled_encoder() {
        let (encoder, entered, release) = stalled();
        let queues = FrameQueues::start(&["scene".into()], encoder.clone() as Arc<dyn FrameSink>);
        queues.enqueue(frame("scene", 1));
        assert_eq!(entered.recv_timeout(Duration::from_secs(5)), Ok(1));
        queues.enqueue(frame("scene", 2));

        // Dropping does not wait for the stalled encoder.
        let started = Instant::now();
        drop(queues);
        assert!(started.elapsed() < Duration::from_secs(1));

        // Once released, the thread ends without pushing the frame that was
        // still waiting, and lets go of the encoder.
        release.send(()).unwrap();
        wait_for("the thread to end", || Arc::strong_count(&encoder) == 1);
        let stamps: Vec<i64> = encoder
            .pushed
            .lock()
            .unwrap()
            .iter()
            .map(|(_, stamp, _)| *stamp)
            .collect();
        assert_eq!(stamps, [1]);
    }
}
