//! Data-channel request correlation (`reactor_wire.v1`, protobuf).
//!
//! Mirrors [`crate::control::ControlCorrelator`]: a request carries a
//! generated `request_id` (`data_1`, `data_2`, ...) and `kind: Request`;
//! the correlated response is matched by that id when it arrives. A
//! response's `payload` oneof may itself be unset — a handler that returned
//! no message acks with just a matching `request_id` — and that still
//! resolves the correlation, as `None` rather than being dropped. An inbound
//! message with an empty `request_id` (`kind: Notification`) is an
//! unprompted broadcast rather than a reply to any request — it matches
//! nothing and is dispatched as a `message` event.
//!
//! Correlation decides who gets an *awaited* value, not who gets an event:
//! a correlated reply carrying a message is dispatched as a `message` event
//! as well, so a listener sees it alongside the resolved call. Only a
//! correlated *error* is withheld from the event surface, because the
//! awaiting caller already received it. Timeouts are
//! enforced by the caller (see [`crate::reactor::Reactor`]) racing the
//! receiver against a platform sleep, then calling [`DataCorrelator::cancel`].

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;

use futures::channel::oneshot;
use prost::Message as _;

use crate::error::CoreError;
use crate::protocol::wire::v1::common::MessageKind;
use crate::protocol::wire::v1::data::{
    data_client_message, data_server_message, DataClientMessage, DataServerMessage,
};
use crate::protocol::wire::v1::step::TrackFrames;
use crate::step::TrackOutput;

type DataResult = Result<Option<data_server_message::Payload>, CoreError>;

/// A data-channel request ready to send.
pub struct PendingData {
    /// Serialized request to write to the data channel.
    pub payload: Vec<u8>,
    pub request_id: String,
    /// Resolves when the correlated response arrives.
    pub receiver: oneshot::Receiver<DataResult>,
}

/// A decoded inbound data-channel payload, and whether it resolved a
/// pending [`DataCorrelator::begin`] request.
pub struct HandledMessage {
    pub payload: Option<data_server_message::Payload>,
    /// `true` when this reply's `request_id` matched (and resolved) a
    /// pending `send_command()` call.
    ///
    /// This gates **error** reporting only: a correlated failure already
    /// reached the caller as `CoreError::CommandRequest`, so raising it on
    /// the `error` event too would double-report it. A correlated *message*
    /// is still dispatched as a `message` event — see
    /// [`DataCorrelator::handle_message`].
    pub correlated: bool,
}

/// Correlates data-channel commands with their responses.
#[derive(Default)]
pub struct DataCorrelator {
    counter: AtomicU64,
    /// Keyed by `request_id`; the stored command name lets `fail_all`
    /// report which command a disconnect-time rejection belongs to.
    pending: Mutex<HashMap<String, (String, oneshot::Sender<DataResult>)>>,
    /// When each correlated reply was read off the channel and when it
    /// resolved its request, by `request_id`, for the awaiting caller to take
    /// with [`DataCorrelator::take_arrival`].
    arrivals: Mutex<HashMap<String, ReplyArrival>>,
    /// The tracks of each correlated step result, decoded as the result
    /// arrived, by `request_id`, for the awaiting step to take with
    /// [`DataCorrelator::take_step_tracks`].
    step_tracks: Mutex<HashMap<String, DecodedTracks>>,
    /// The step results handed to an awaiting step, counted before each is
    /// handed over ([`DataCorrelator::step_results_received`]).
    step_results: AtomicU64,
}

/// A step result's tracks, decoded, or the first failure decoding them.
pub type DecodedTracks = Result<Vec<TrackOutput>, CoreError>;

/// Decodes a step result's tracks as it arrives. See
/// [`DataCorrelator::handle_message_at`].
pub type StepTrackDecoder<'a> = &'a dyn Fn(Vec<TrackFrames>) -> DecodedTracks;

/// When a correlated reply was read off the channel, and when it resolved its
/// request after being decoded, on the platform's monotonic clock.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ReplyArrival {
    pub arrived_ms: f64,
    pub resolved_ms: f64,
}

/// Serialize a fire-and-forget data-channel message, such as `PushFrames`:
/// `kind: Notification` with an empty `request_id`, so nothing is registered
/// for a reply that never comes.
pub fn encode_notification(payload: data_client_message::Payload) -> Vec<u8> {
    DataClientMessage {
        request_id: String::new(),
        kind: MessageKind::Notification as i32,
        payload: Some(payload),
    }
    .encode_to_vec()
}

impl DataCorrelator {
    pub fn new() -> Self {
        Self::default()
    }

    /// Build a request and register it for correlation.
    ///
    /// Only for a payload that is answered: `PushFrames` gets no reply, so it
    /// goes out through [`encode_notification`] instead, or it would be held
    /// here until teardown.
    pub fn begin(&self, payload: data_client_message::Payload) -> PendingData {
        let command = match &payload {
            data_client_message::Payload::Command(c) => c.r#type.clone(),
            data_client_message::Payload::RequestStep(_) => "request_step".to_string(),
            data_client_message::Payload::PushFrames(_) => {
                debug_assert!(
                    false,
                    "PushFrames is a notification: use encode_notification"
                );
                "push_frames".to_string()
            }
            data_client_message::Payload::Error(_) => "command".to_string(),
        };
        let id = self.counter.fetch_add(1, Ordering::SeqCst) + 1;
        let request_id = format!("data_{id}");
        let message = DataClientMessage {
            request_id: request_id.clone(),
            kind: MessageKind::Request as i32,
            payload: Some(payload),
        };
        let (tx, receiver) = oneshot::channel();
        self.pending
            .lock()
            .unwrap()
            .insert(request_id.clone(), (command, tx));
        PendingData {
            payload: message.encode_to_vec(),
            request_id,
            receiver,
        }
    }

    /// Feed an inbound data-channel payload. Resolves the pending request it
    /// correlates to, if any, and always returns the decoded payload so the
    /// caller can additionally dispatch it as a public event — a command's
    /// awaited reply is still broadcast as a `message` event for listeners
    /// that prefer that surface.
    pub fn handle_message(&self, raw: &[u8]) -> Option<HandledMessage> {
        self.handle_message_at(raw, None, None)
    }

    /// [`DataCorrelator::handle_message`], noting with *clock* when the
    /// message was read and when it resolved its request. The times are kept
    /// for a reply that resolves a request, before the request resolves, so
    /// the awaiting caller always finds them.
    ///
    /// With *decode_step*, a step result's tracks are decoded here, as the
    /// result arrives, before it resolves its step: results are decoded in
    /// the order they arrive whatever order their steps are awaited in, which
    /// a stream decoded across results needs. The result then resolves with
    /// no tracks, and its step takes the decoded ones with
    /// [`DataCorrelator::take_step_tracks`]. A result no step awaits any more
    /// (its step gave up) is decoded all the same, so the streams keep up,
    /// and its tracks are dropped.
    pub fn handle_message_at(
        &self,
        raw: &[u8],
        clock: Option<&dyn Fn() -> f64>,
        decode_step: Option<StepTrackDecoder<'_>>,
    ) -> Option<HandledMessage> {
        let arrived_ms = clock.map(|now| now());
        let message = match DataServerMessage::decode(raw) {
            Ok(m) => m,
            Err(error) => {
                log::warn!("unparseable data message: {error}");
                return None;
            }
        };
        // A bodyless command acknowledgement (a handler that returned no
        // message) carries a matching request_id but leaves the `payload`
        // oneof entirely unset. `None` still resolves the pending
        // correlation below instead of being silently dropped.
        let mut payload = message.payload;
        let request_id = message.request_id;
        let waiter = if request_id.is_empty() {
            None
        } else {
            self.pending.lock().unwrap().remove(&request_id)
        };
        let mut decoded = None;
        if let (Some(decode_step), Some(data_server_message::Payload::StepResult(result))) =
            (decode_step, payload.as_mut())
        {
            decoded = Some(decode_step(std::mem::take(&mut result.tracks)));
        }
        let mut correlated = false;
        if !request_id.is_empty() {
            match waiter {
                // A step's result goes to its step() call alone, and can carry
                // megabytes of frames: moved there, not copied for a caller
                // that has nothing to dispatch for it.
                Some((_, tx))
                    if matches!(payload, Some(data_server_message::Payload::StepResult(_))) =>
                {
                    if let Some(decoded) = decoded {
                        self.step_tracks
                            .lock()
                            .unwrap()
                            .insert(request_id.clone(), decoded);
                    }
                    // Counted before it is handed over, so the step that
                    // takes it reads a count that includes it.
                    self.step_results.fetch_add(1, Ordering::SeqCst);
                    if tx.send(Ok(payload)).is_err() {
                        // Its step gave up: nobody took it.
                        self.step_results.fetch_sub(1, Ordering::SeqCst);
                        self.step_tracks.lock().unwrap().remove(&request_id);
                    }
                    return Some(HandledMessage {
                        payload: None,
                        correlated: true,
                    });
                }
                Some((_, tx)) => {
                    if let (Some(now), Some(arrived_ms)) = (clock, arrived_ms) {
                        self.arrivals.lock().unwrap().insert(
                            request_id.clone(),
                            ReplyArrival {
                                arrived_ms,
                                resolved_ms: now(),
                            },
                        );
                    }
                    // Kept before the request resolves, so the awaiting caller
                    // finds it; dropped when no caller is left to take it (its
                    // future was cancelled), or it would stay forever.
                    if tx.send(Ok(payload.clone())).is_err() {
                        self.arrivals.lock().unwrap().remove(&request_id);
                    }
                    correlated = true;
                }
                None => {
                    log::warn!("data response for unknown request_id {request_id}");
                }
            }
        }
        Some(HandledMessage {
            payload,
            correlated,
        })
    }

    /// How many step results were handed to the step that awaited each.
    /// Counted as each is handed over, before its step can read it, so the
    /// step reads a count that includes its own result: the result's place
    /// among them, when no other step ran at once.
    pub fn step_results_received(&self) -> u64 {
        self.step_results.load(Ordering::SeqCst)
    }

    /// Forget a request (after a timeout) so a late response is not
    /// delivered to a dropped receiver.
    pub fn cancel(&self, request_id: &str) {
        self.pending.lock().unwrap().remove(request_id);
        self.arrivals.lock().unwrap().remove(request_id);
        self.step_tracks.lock().unwrap().remove(request_id);
    }

    /// When the reply to *request_id* was read and resolved, if it was noted,
    /// and forget it.
    pub fn take_arrival(&self, request_id: &str) -> Option<ReplyArrival> {
        self.arrivals.lock().unwrap().remove(request_id)
    }

    /// The tracks of the step result that answered *request_id*, decoded as
    /// it arrived, and forget them. `None` when the result was not decoded
    /// on arrival: its tracks are still in it.
    pub fn take_step_tracks(&self, request_id: &str) -> Option<DecodedTracks> {
        self.step_tracks.lock().unwrap().remove(request_id)
    }

    /// Reject every in-flight request (on disconnect).
    pub fn fail_all(&self, reason: &str) {
        let pending = std::mem::take(&mut *self.pending.lock().unwrap());
        for (request_id, (command, tx)) in pending {
            let _ = tx.send(Err(CoreError::CommandRequest {
                command,
                code: crate::error::codes::DISCONNECTED.to_string(),
                message: format!("{reason} (request_id={request_id})"),
            }));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::wire::v1::common::Error;
    use crate::protocol::wire::v1::model::{Command, ModelMessage};

    fn encode_response(request_id: &str, payload: data_server_message::Payload) -> Vec<u8> {
        DataServerMessage {
            request_id: request_id.to_string(),
            kind: MessageKind::Response as i32,
            payload: Some(payload),
        }
        .encode_to_vec()
    }

    #[test]
    fn resolves_success_response() {
        let c = DataCorrelator::new();
        let mut pending = c.begin(data_client_message::Payload::Command(Command {
            r#type: "get_state".into(),
            data: None,
            uploads: Default::default(),
        }));
        assert_eq!(pending.request_id, "data_1");
        let bytes = encode_response(
            &pending.request_id,
            data_server_message::Payload::Message(ModelMessage {
                r#type: "get_state_reply".into(),
                data: None,
            }),
        );
        let handled = c.handle_message(&bytes).unwrap();
        assert!(handled.correlated);
        assert!(matches!(
            pending.receiver.try_recv().unwrap().unwrap(),
            Ok(Some(data_server_message::Payload::Message(_)))
        ));
    }

    #[test]
    fn resolves_a_bodyless_ack_as_none() {
        // `encode_command_ack` (reactor-runtime) replies to a handler that
        // returned nothing with a `Response` carrying the matching
        // request_id but no `message`/`error` — the `payload` oneof itself is
        // unset. That must still resolve the pending correlation, as `None`,
        // rather than being silently dropped.
        let c = DataCorrelator::new();
        let mut pending = c.begin(data_client_message::Payload::Command(Command {
            r#type: "set_paused".into(),
            data: None,
            uploads: Default::default(),
        }));
        let bytes = DataServerMessage {
            request_id: pending.request_id.clone(),
            kind: MessageKind::Response as i32,
            payload: None,
        }
        .encode_to_vec();

        let handled = c.handle_message(&bytes).unwrap();
        assert!(handled.correlated);
        assert!(handled.payload.is_none());
        assert!(matches!(
            pending.receiver.try_recv().unwrap().unwrap(),
            Ok(None)
        ));
    }

    #[test]
    fn resolves_error_response() {
        let c = DataCorrelator::new();
        let mut pending = c.begin(data_client_message::Payload::Command(Command {
            r#type: "get_state".into(),
            data: None,
            uploads: Default::default(),
        }));
        let bytes = encode_response(
            &pending.request_id,
            data_server_message::Payload::Error(Error {
                code: "BAD_COMMAND".into(),
                message: "unknown command".into(),
                track: None,
                stream_id: None,
            }),
        );
        let handled = c.handle_message(&bytes).unwrap();
        assert!(handled.correlated);
        match pending.receiver.try_recv().unwrap().unwrap().unwrap() {
            Some(data_server_message::Payload::Error(e)) => {
                assert_eq!(e.code, "BAD_COMMAND");
            }
            other => panic!("unexpected: {other:?}"),
        }
        match handled.payload {
            Some(data_server_message::Payload::Error(e)) => assert_eq!(e.code, "BAD_COMMAND"),
            other => panic!("unexpected: {other:?}"),
        }
    }

    #[test]
    fn notifications_are_returned_without_correlating() {
        let c = DataCorrelator::new();
        let bytes = DataServerMessage {
            request_id: String::new(),
            kind: MessageKind::Notification as i32,
            payload: Some(data_server_message::Payload::Message(ModelMessage {
                r#type: "emit".into(),
                data: None,
            })),
        }
        .encode_to_vec();
        let handled = c.handle_message(&bytes).unwrap();
        assert!(!handled.correlated);
        assert!(matches!(
            handled.payload,
            Some(data_server_message::Payload::Message(_))
        ));
    }

    #[test]
    fn unknown_request_id_still_returns_the_decoded_payload_uncorrelated() {
        let c = DataCorrelator::new();
        let bytes = encode_response(
            "data_99",
            data_server_message::Payload::Error(Error {
                code: "X".into(),
                message: "y".into(),
                track: None,
                stream_id: None,
            }),
        );
        let handled = c.handle_message(&bytes).unwrap();
        assert!(!handled.correlated);
    }

    /// A step's one response is its `StepResult`: the first message bearing
    /// the step's request_id resolves it, and nothing else arrives for it.
    #[test]
    fn a_step_result_resolves_its_step() {
        use crate::protocol::wire::v1::step::{
            RequestStep, StepFailureCode, StepFileRef, StepResult,
        };

        let c = DataCorrelator::new();
        let mut pending = c.begin(data_client_message::Payload::RequestStep(
            RequestStep::default(),
        ));
        let result = encode_response(
            &pending.request_id,
            data_server_message::Payload::StepResult(StepResult {
                step: 1,
                tracks: vec![],
                elapsed_seconds: 0.0,
                files: vec![StepFileRef {
                    name: "f.bin".into(),
                    content_type: "application/octet-stream".into(),
                    size: 3,
                }],
                error: None,
                failure_code: StepFailureCode::Unspecified as i32,
                code: None,
                entry: None,
                data: Some(b"actions".to_vec()),
            }),
        );
        let handled = c.handle_message(&result).unwrap();
        assert!(handled.correlated);
        // Moved to the step, not copied back for dispatch.
        assert!(handled.payload.is_none());
        match pending.receiver.try_recv().unwrap().unwrap() {
            Ok(Some(data_server_message::Payload::StepResult(result))) => {
                assert_eq!(result.files.len(), 1);
                assert_eq!(result.data.as_deref(), Some(&b"actions"[..]));
            }
            other => panic!("expected the step result, got {other:?}"),
        }
    }

    /// With a decoder, a step result's tracks are decoded as it arrives and
    /// kept for its step to take once; a result no step awaits is decoded
    /// all the same, and its tracks are not kept.
    #[test]
    fn a_step_results_tracks_are_decoded_on_arrival() {
        use crate::protocol::wire::v1::step::{RequestStep, StepResult};
        use std::cell::RefCell;

        let c = DataCorrelator::new();
        let mut pending = c.begin(data_client_message::Payload::RequestStep(
            RequestStep::default(),
        ));
        let result = |track: &str| {
            data_server_message::Payload::StepResult(StepResult {
                step: 1,
                tracks: vec![TrackFrames {
                    track: track.into(),
                    ..Default::default()
                }],
                ..Default::default()
            })
        };
        let seen = RefCell::new(vec![]);
        let decode = |tracks: Vec<TrackFrames>| {
            seen.borrow_mut()
                .extend(tracks.into_iter().map(|t| t.track));
            Ok(vec![])
        };

        c.handle_message_at(
            &encode_response("data_99", result("late")),
            None,
            Some(&decode),
        )
        .unwrap();
        let handled = c
            .handle_message_at(
                &encode_response(&pending.request_id, result("out")),
                None,
                Some(&decode),
            )
            .unwrap();

        assert!(handled.correlated);
        assert_eq!(*seen.borrow(), ["late", "out"]);
        match pending.receiver.try_recv().unwrap().unwrap() {
            Ok(Some(data_server_message::Payload::StepResult(result))) => {
                assert!(result.tracks.is_empty(), "the step takes them decoded")
            }
            other => panic!("expected the step result, got {other:?}"),
        }
        assert!(matches!(c.take_step_tracks(&pending.request_id), Some(Ok(t)) if t.is_empty()));
        assert!(c.take_step_tracks(&pending.request_id).is_none());
        assert!(c.take_step_tracks("data_99").is_none());
    }

    #[test]
    fn pushed_frames_go_out_as_a_notification_with_nothing_pending() {
        let c = DataCorrelator::new();
        let bytes =
            encode_notification(data_client_message::Payload::PushFrames(Default::default()));
        let message = DataClientMessage::decode(&bytes[..]).unwrap();
        assert!(message.request_id.is_empty());
        assert_eq!(message.kind, MessageKind::Notification as i32);
        assert!(matches!(
            message.payload,
            Some(data_client_message::Payload::PushFrames(_))
        ));
        assert!(c.pending.lock().unwrap().is_empty());
    }

    #[test]
    fn cancel_prevents_late_delivery() {
        let c = DataCorrelator::new();
        let mut pending = c.begin(data_client_message::Payload::Command(Command {
            r#type: "get_state".into(),
            data: None,
            uploads: Default::default(),
        }));
        c.cancel(&pending.request_id);
        let bytes = encode_response(
            &pending.request_id,
            data_server_message::Payload::Message(ModelMessage {
                r#type: "get_state_reply".into(),
                data: None,
            }),
        );
        c.handle_message(&bytes);
        assert!(pending.receiver.try_recv().is_err());
    }

    #[test]
    fn fail_all_rejects_pending_and_preserves_the_command_name() {
        let c = DataCorrelator::new();
        let mut p1 = c.begin(data_client_message::Payload::Command(Command {
            r#type: "get_state".into(),
            data: None,
            uploads: Default::default(),
        }));
        let mut p2 = c.begin(data_client_message::Payload::Command(Command {
            r#type: "set_brightness".into(),
            data: None,
            uploads: Default::default(),
        }));
        c.fail_all("disconnected");
        match p1.receiver.try_recv().unwrap().unwrap().unwrap_err() {
            CoreError::CommandRequest { command, .. } => assert_eq!(command, "get_state"),
            other => panic!("unexpected: {other:?}"),
        }
        match p2.receiver.try_recv().unwrap().unwrap().unwrap_err() {
            CoreError::CommandRequest { command, .. } => assert_eq!(command, "set_brightness"),
            other => panic!("unexpected: {other:?}"),
        }
    }

    #[test]
    fn a_correlated_reply_notes_when_it_arrived_and_resolved() {
        let c = DataCorrelator::new();
        let pending = c.begin(data_client_message::Payload::Command(Command {
            r#type: "get_state".into(),
            data: None,
            uploads: Default::default(),
        }));
        let bytes = encode_response(
            &pending.request_id,
            data_server_message::Payload::Message(ModelMessage {
                r#type: "get_state_reply".into(),
                data: None,
            }),
        );
        let ticks = std::cell::Cell::new(10.0);
        let clock = || {
            ticks.set(ticks.get() + 1.0);
            ticks.get()
        };

        c.handle_message_at(&bytes, Some(&clock), None).unwrap();

        assert_eq!(
            c.take_arrival(&pending.request_id),
            Some(ReplyArrival {
                arrived_ms: 11.0,
                resolved_ms: 12.0,
            })
        );
        // Taken once.
        assert_eq!(c.take_arrival(&pending.request_id), None);
    }

    #[test]
    fn a_reply_with_no_waiting_request_notes_nothing() {
        let c = DataCorrelator::new();
        let bytes = encode_response(
            "data_99",
            data_server_message::Payload::Message(ModelMessage {
                r#type: "late".into(),
                data: None,
            }),
        );
        let clock = || 1.0;

        c.handle_message_at(&bytes, Some(&clock), None).unwrap();

        assert_eq!(c.take_arrival("data_99"), None);
    }

    #[test]
    fn a_reply_to_a_cancelled_caller_keeps_no_arrival() {
        let c = DataCorrelator::new();
        let pending = c.begin(data_client_message::Payload::Command(Command {
            r#type: "get_state".into(),
            data: None,
            uploads: Default::default(),
        }));
        let request_id = pending.request_id.clone();
        // The caller's future was dropped: nothing awaits the reply any more.
        drop(pending.receiver);
        let bytes = encode_response(
            &request_id,
            data_server_message::Payload::Message(ModelMessage {
                r#type: "late".into(),
                data: None,
            }),
        );
        let clock = || 1.0;

        c.handle_message_at(&bytes, Some(&clock), None).unwrap();

        assert!(c.arrivals.lock().unwrap().is_empty());
    }
}
