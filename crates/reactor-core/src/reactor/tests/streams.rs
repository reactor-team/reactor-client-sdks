//! Tests of streams in [`crate::reactor`]: [`Reactor::open_stream`] and the
//! [`InputStream`] it opens, on a peer that records what the data channel
//! carries.

use super::stepped::{make_ready_reactor, DataPeer};
use super::*;

use crate::protocol::session::TrackKind as SessionKind;

fn track(
    name: &str,
    kind: SessionKind,
    direction: TrackDirection,
    streams: bool,
) -> TrackCapability {
    TrackCapability {
        name: name.into(),
        kind,
        direction,
        streams,
    }
}

/// A ready reactor in `generation` mode whose session has two input tracks
/// that take streams, `mic` and `cam`, one that does not, `line`, and an
/// output track.
fn ready(generation: GenerationMode, max: usize) -> (Arc<DataPeer>, Arc<Reactor>) {
    let peer = Arc::new(DataPeer::new(max));
    let reactor = make_ready_reactor(peer.clone(), generation);
    reactor.state.lock().unwrap().capabilities = Some(Capabilities {
        protocol_version: "1.0".into(),
        tracks: vec![
            track("mic", SessionKind::Audio, TrackDirection::Sendonly, true),
            track("cam", SessionKind::Video, TrackDirection::Sendonly, true),
            track("line", SessionKind::Audio, TrackDirection::Sendonly, false),
            track(
                "main_video",
                SessionKind::Video,
                TrackDirection::Recvonly,
                false,
            ),
        ],
        commands: None,
        emission_fps: None,
    });
    (peer, reactor)
}

/// The tracks each message on the data channel carries, for messages that
/// are a `PushFrames`.
fn pushes(peer: &DataPeer) -> Vec<TrackFrames> {
    peer.sent()
        .into_iter()
        .map(|message| match message.payload {
            Some(data_client_message::Payload::PushFrames(push)) => {
                assert_eq!(push.tracks.len(), 1, "a stream message carries one track");
                push.tracks.into_iter().next().unwrap()
            }
            other => panic!("expected a PushFrames, got {other:?}"),
        })
        .collect()
}

/// Little-endian int16 samples, back from a frame's bytes.
fn samples(frame: &Frame) -> Vec<i16> {
    frame
        .data
        .chunks_exact(2)
        .map(|b| i16::from_le_bytes([b[0], b[1]]))
        .collect()
}

fn is_invalid_state(result: Result<(), CoreError>, says: &str) -> bool {
    matches!(result, Err(CoreError::InvalidState(message)) if message.contains(says))
}

/// A stream opens only on an input track the runtime marks for streams, of a
/// ready session, and opening one sends nothing.
#[tokio::test]
async fn open_stream_refuses_what_cannot_take_a_stream_and_sends_nothing() {
    let (peer, reactor) = ready(GenerationMode::Streamed, usize::MAX);

    let refusal = |track: &str| match reactor.open_stream(track) {
        Err(CoreError::InvalidState(message)) => message,
        other => panic!("expected INVALID_STATE for '{track}', got {other:?}"),
    };
    assert!(refusal("nope").contains("its input tracks are: [mic, cam, line]"));
    assert!(refusal("main_video").contains("is an output track"));
    assert!(refusal("line").contains("reactor-runtime 3.13.0 or later"));

    reactor.state.lock().unwrap().status = ReactorStatus::Disconnected;
    assert!(refusal("mic").contains("needs a connected session"));

    reactor.state.lock().unwrap().status = ReactorStatus::Ready;
    let stream = reactor.open_stream("mic").unwrap();
    assert_eq!(stream.id(), "stream-1");
    assert_eq!(stream.track_name(), "mic");
    assert_eq!(reactor.open_stream("mic").unwrap().id(), "stream-2");
    assert!(peer.sent().is_empty());
}

/// The first write sends the stream's id and rate with planar int16 frames,
/// and `end` sends the stream's end with no frames, once.
#[tokio::test]
async fn an_audio_stream_sends_its_id_rate_and_end() {
    let (peer, reactor) = ready(GenerationMode::Streamed, usize::MAX);
    let stream = reactor.open_stream("mic").unwrap();

    // Two frames of left/right: L1 R1 L2 R2.
    stream.write_audio(&[1, -1, 2, -2], 24_000, 2).unwrap();
    stream.write_audio(&[3, -3], 24_000, 2).unwrap();
    stream.end().unwrap();
    stream.end().unwrap();

    let sent = pushes(&peer);
    assert_eq!(sent.len(), 3);
    for message in &sent {
        assert_eq!(message.track, "mic");
        assert_eq!(message.kind, WireTrackKind::Audio as i32);
        assert_eq!(message.stream_id.as_deref(), Some("stream-1"));
        assert_eq!(message.rate, 24_000.0);
    }
    let first = &sent[0].frames[0];
    assert_eq!(first.encoding, FrameEncoding::Raw as i32);
    assert_eq!(first.dtype, "int16");
    assert_eq!(first.shape, vec![2, 2]);
    assert_eq!(samples(first), vec![1, 2, -1, -2]);
    assert!(!sent[0].stream_end && !sent[1].stream_end);
    assert!(sent[2].stream_end);
    assert!(sent[2].frames.is_empty());

    assert!(is_invalid_state(
        stream.write_audio(&[4], 24_000, 1),
        "the stream has ended"
    ));
    assert_eq!(peer.sent().len(), 3);
}

/// What a write cannot send is refused at once, sending nothing, and the
/// stream goes on.
#[tokio::test]
async fn a_write_that_does_not_fit_the_stream_sends_nothing() {
    let (peer, reactor) = ready(GenerationMode::Streamed, usize::MAX);
    let mic = reactor.open_stream("mic").unwrap();
    let cam = reactor.open_stream("cam").unwrap();

    assert!(is_invalid_state(
        mic.write_video(&[0; 4], 1, 1, PixelLayout::Bgra, None),
        "takes no video"
    ));
    assert!(is_invalid_state(
        cam.write_audio(&[0], 24_000, 1),
        "takes no audio"
    ));
    assert!(is_invalid_state(
        mic.write_audio(&[0], 7_999, 1),
        "outside 8000..=192000 Hz"
    ));
    assert!(is_invalid_state(
        mic.write_audio(&[0; 9], 24_000, 9),
        "outside 1..=8"
    ));
    assert!(is_invalid_state(
        mic.write_audio(&[], 24_000, 1),
        "do not make whole frames"
    ));
    assert!(is_invalid_state(
        mic.write_audio(&[0; 3], 24_000, 2),
        "do not make whole frames"
    ));
    assert!(is_invalid_state(
        cam.write_video(&[0; 5], 2, 1, PixelLayout::Bgra, None),
        "5 bytes are not a 2x1 picture"
    ));
    assert!(peer.sent().is_empty());

    mic.write_audio(&[0; 2], 48_000, 2).unwrap();
    assert!(is_invalid_state(
        mic.write_audio(&[0], 24_000, 1),
        "started at 48000 Hz and 2 channels"
    ));
    assert_eq!(peer.sent().len(), 1);
    mic.write_audio(&[0; 2], 48_000, 2).unwrap();
    assert_eq!(peer.sent().len(), 2);
}

/// An audio write larger than one message goes out as several, each within
/// the limit, cut on whole frames, with no sample lost or reordered.
#[tokio::test]
async fn a_long_audio_write_is_split_to_the_message_limit() {
    let max = 600;
    let (peer, reactor) = ready(GenerationMode::Streamed, max);
    let stream = reactor.open_stream("mic").unwrap();
    let written: Vec<i16> = (0..2_000).collect();

    stream.write_audio(&written, 16_000, 2).unwrap();

    let bytes = peer.sent_bytes();
    assert!(
        bytes.len() > 1,
        "expected a split, got {} message",
        bytes.len()
    );
    assert!(bytes.iter().all(|message| message.len() <= max));
    let mut left = vec![];
    let mut right = vec![];
    for message in pushes(&peer) {
        assert_eq!(message.stream_id.as_deref(), Some("stream-1"));
        assert_eq!(message.frames.len(), 1);
        let frame = &message.frames[0];
        let per_channel = frame.shape[1] as usize;
        let planar = samples(frame);
        left.extend_from_slice(&planar[..per_channel]);
        right.extend_from_slice(&planar[per_channel..]);
    }
    let expected_left: Vec<i16> = written.iter().copied().step_by(2).collect();
    let expected_right: Vec<i16> = written.iter().copied().skip(1).step_by(2).collect();
    assert_eq!(left, expected_left);
    assert_eq!(right, expected_right);
}

/// A limit that cannot hold one frame of samples refuses the write.
#[tokio::test]
async fn a_limit_too_small_for_one_sample_refuses_the_write() {
    let (peer, reactor) = ready(GenerationMode::Streamed, 40);
    let stream = reactor.open_stream("mic").unwrap();

    assert!(matches!(
        stream.write_audio(&[0; 2], 24_000, 2),
        Err(CoreError::MessageTooLarge { max: 40, .. })
    ));
    assert!(peer.sent().is_empty());
}

/// A picture goes out as one RGB frame with its capture time; one larger
/// than a message is refused, since a picture cannot be split.
#[tokio::test]
async fn a_video_stream_sends_rgb_pictures_and_refuses_one_over_the_limit() {
    let (peer, reactor) = ready(GenerationMode::Streamed, 200);
    let stream = reactor.open_stream("cam").unwrap();

    stream
        .write_video(
            &[1, 2, 3, 255, 4, 5, 6, 255],
            2,
            1,
            PixelLayout::Bgra,
            Some(42),
        )
        .unwrap();
    assert!(matches!(
        stream.write_video(&[0; 100 * 3], 10, 10, PixelLayout::Rgb, None),
        Err(CoreError::MessageTooLarge { max: 200, .. })
    ));

    let sent = pushes(&peer);
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0].kind, WireTrackKind::Video as i32);
    assert_eq!(sent[0].rate, 0.0);
    let frame = &sent[0].frames[0];
    assert_eq!(frame.shape, vec![1, 2, 3]);
    assert_eq!(frame.data, vec![3, 2, 1, 6, 5, 4]);
    assert_eq!(frame.capture_time_us, Some(42));
    assert_eq!(frame.metadata, None);
}

/// After the runtime refuses a stream, its handle refuses every write and
/// its end, naming the stream, and sends nothing more. Other streams go on.
#[tokio::test]
async fn a_refused_stream_refuses_its_writes_and_its_end() {
    let (peer, reactor) = ready(GenerationMode::Streamed, usize::MAX);
    let refused = reactor.open_stream("mic").unwrap();
    let other = reactor.open_stream("mic").unwrap();
    refused.write_audio(&[1], 24_000, 1).unwrap();

    reactor.on_data_message(&encode_data_response(
        "",
        data_server_message::Payload::Error(crate::protocol::wire::v1::common::Error {
            code: codes::STREAM_REFUSED.into(),
            message: "a fifth stream on the track".into(),
            track: Some("mic".into()),
            stream_id: Some("stream-1".into()),
        }),
    ));

    for result in [refused.write_audio(&[2], 24_000, 1), refused.end()] {
        match result {
            Err(error @ CoreError::StreamRefused { .. }) => {
                assert_eq!(error.code(), codes::STREAM_REFUSED);
                let details = error.details(None);
                assert_eq!(details.track.as_deref(), Some("mic"));
                assert_eq!(details.stream_id.as_deref(), Some("stream-1"));
                assert!(!details.recoverable);
            }
            other => panic!("expected StreamRefused, got {other:?}"),
        }
    }
    other.write_audio(&[3], 24_000, 1).unwrap();
    drop(refused);
    assert_eq!(pushes(&peer).len(), 2);
}

/// A stream ends with its connection: once a new connection begins, a
/// write is refused and `end` has nothing left to send.
#[tokio::test]
async fn a_stream_ends_when_its_connection_is_replaced() {
    let (peer, reactor) = ready(GenerationMode::Streamed, usize::MAX);
    let stream = reactor.open_stream("mic").unwrap();
    stream.write_audio(&[1], 24_000, 1).unwrap();

    reactor.stage_times.begin_connection();

    assert!(is_invalid_state(
        stream.write_audio(&[2], 24_000, 1),
        "ended when its connection closed"
    ));
    stream.end().unwrap();
    drop(stream);
    assert_eq!(pushes(&peer).len(), 1);
}

/// While the session is not ready the write fails and the stream stays
/// open, to go on once the same connection is ready again.
#[tokio::test]
async fn a_write_while_not_ready_fails_and_the_stream_goes_on() {
    let (peer, reactor) = ready(GenerationMode::Streamed, usize::MAX);
    let stream = reactor.open_stream("mic").unwrap();

    reactor.state.lock().unwrap().status = ReactorStatus::Waiting;
    assert!(matches!(
        stream.write_audio(&[1], 24_000, 1),
        Err(CoreError::Disconnected(_))
    ));
    reactor.state.lock().unwrap().status = ReactorStatus::Ready;
    stream.write_audio(&[2], 24_000, 1).unwrap();

    let sent = pushes(&peer);
    assert_eq!(sent.len(), 1);
    assert_eq!(samples(&sent[0].frames[0]), vec![2]);
}

/// Dropping a handle whose stream sent frames ends the stream; dropping one
/// that sent nothing sends nothing, and neither does ending it.
#[tokio::test]
async fn dropping_a_started_stream_ends_it() {
    let (peer, reactor) = ready(GenerationMode::Streamed, usize::MAX);
    let unused = reactor.open_stream("mic").unwrap();
    unused.end().unwrap();
    drop(unused);
    drop(reactor.open_stream("mic").unwrap());
    assert!(peer.sent().is_empty());

    let stream = reactor.open_stream("mic").unwrap();
    stream.write_audio(&[1], 24_000, 1).unwrap();
    drop(stream);

    let sent = pushes(&peer);
    assert_eq!(sent.len(), 2);
    assert_eq!(sent[1].stream_id.as_deref(), Some("stream-3"));
    assert!(sent[1].stream_end);
}

/// In a stepped session a stream's frames keep their place among the steps:
/// written after a step began, they go out behind it, and they never ride in
/// a step's `media_input`. Encoded step frames need not be negotiated.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_stepped_stream_keeps_its_place_among_the_steps() {
    let (peer, reactor) = ready(GenerationMode::Stepped, usize::MAX);
    assert!(!reactor.state.lock().unwrap().encoded_step_frames);
    let stream = reactor.open_stream("mic").unwrap();

    stream.write_audio(&[1], 24_000, 1).unwrap();
    let request = reactor.begin_step(Value::Null, vec![]).unwrap();
    stream.write_audio(&[2], 24_000, 1).unwrap();

    let sent = peer.sent();
    assert_eq!(sent.len(), 3);
    assert!(matches!(
        sent[0].payload,
        Some(data_client_message::Payload::PushFrames(_))
    ));
    match &sent[1].payload {
        Some(data_client_message::Payload::RequestStep(step)) => {
            assert!(step.media_input.is_empty());
        }
        other => panic!("expected the step second, got {other:?}"),
    }
    assert!(matches!(
        sent[2].payload,
        Some(data_client_message::Payload::PushFrames(_))
    ));
    assert!(reactor.step_inputs.is_empty());
    drop(reactor.send_step(request));
}
