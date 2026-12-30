use std::thread;
use std::time::Duration;

use reactor_robot::{Capture, CaptureError, Clock, Image, PixelFormat};
use serde_json::json;

const W: u32 = 4;
const H: u32 = 2;

fn pixels(shade: u8) -> Vec<u8> {
    vec![shade; (W * H * 3) as usize]
}

#[test]
fn every_frame_and_the_state_carry_the_capture_stamp() {
    let clock = Clock::new();
    let mut cap = Capture::new(&clock);
    let stamp = cap.capture_time_us();

    cap.frame("scene", Image::rgb8(W, H, &pixels(1))).unwrap();
    // However late a frame is added, it keeps the capture's stamp.
    thread::sleep(Duration::from_millis(5));
    cap.frame("wrist", Image::rgb8(W, H, &pixels(2))).unwrap();
    cap.state(json!({"joints": [0.1, 0.2]})).unwrap();

    assert_eq!(cap.capture_time_us(), stamp);
    let tracks: Vec<_> = cap.frames().iter().map(|f| f.track.as_str()).collect();
    assert_eq!(tracks, ["scene", "wrist"]);
    for frame in cap.frames() {
        assert_eq!(frame.capture_time_us, stamp, "track {}", frame.track);
    }
    assert_eq!(cap.captured_state(), Some(&json!({"joints": [0.1, 0.2]})));
}

#[test]
fn two_captures_get_increasing_stamps() {
    let clock = Clock::new();
    let first = Capture::new(&clock);
    thread::sleep(Duration::from_millis(1));
    let second = Capture::new(&clock);
    assert!(
        second.capture_time_us() > first.capture_time_us(),
        "{} then {}",
        first.capture_time_us(),
        second.capture_time_us()
    );
}

#[test]
fn captures_in_a_row_never_go_back() {
    let clock = Clock::new();
    let mut previous = Capture::new(&clock).capture_time_us();
    for _ in 0..10_000 {
        let now = Capture::new(&clock).capture_time_us();
        assert!(now >= previous, "{previous} -> {now}");
        previous = now;
    }
}

#[test]
fn the_callers_buffer_can_be_reused_after_frame_returns() {
    let clock = Clock::new();
    let mut buffer = pixels(10);
    let mut cap = Capture::new(&clock);
    cap.frame("scene", Image::rgb8(W, H, &buffer)).unwrap();

    // The driver writes its next image into the same buffer.
    buffer.fill(200);
    drop(buffer);

    let frame = &cap.frames()[0];
    assert_eq!(frame.data, pixels(10));
    assert_eq!((frame.width, frame.height), (W, H));
    assert_eq!(frame.format, PixelFormat::Rgb8);
}

#[test]
fn an_explicit_stamp_overrides_the_capture_stamp_for_that_frame_only() {
    let clock = Clock::new();
    let mut cap = Capture::new(&clock);
    let stamp = cap.capture_time_us();
    // The process-wide epoch may be only microseconds old, so stamp after it.
    let hardware = stamp + 1_500;

    cap.frame_at("scene", Image::rgb8(W, H, &pixels(1)), hardware)
        .unwrap();
    cap.frame("wrist", Image::rgb8(W, H, &pixels(2))).unwrap();
    cap.state(json!({})).unwrap();

    assert_eq!(cap.frames()[0].capture_time_us, hardware);
    assert_eq!(cap.frames()[1].capture_time_us, stamp);
    assert_eq!(cap.capture_time_us(), stamp);
}

#[test]
fn a_negative_explicit_stamp_is_refused() {
    let mut cap = Capture::new(&Clock::new());
    let err = cap
        .frame_at("scene", Image::rgb8(W, H, &pixels(1)), -1)
        .unwrap_err();
    assert!(matches!(
        err,
        CaptureError::NegativeStamp {
            capture_time_us: -1,
            ..
        }
    ));
    assert!(cap.frames().is_empty());
}

#[test]
fn a_buffer_that_does_not_match_the_dimensions_is_refused() {
    let mut cap = Capture::new(&Clock::new());
    let short = vec![0u8; (W * H * 3 - 1) as usize];
    let err = cap.frame("scene", Image::rgb8(W, H, &short)).unwrap_err();
    assert_eq!(
        err,
        CaptureError::WrongBufferSize {
            track: "scene".into(),
            width: W,
            height: H,
            format: PixelFormat::Rgb8,
            expected: (W * H * 3) as usize,
            actual: short.len(),
        }
    );
    assert!(cap.frames().is_empty());
}

#[test]
fn an_empty_image_is_refused() {
    let mut cap = Capture::new(&Clock::new());
    let err = cap.frame("scene", Image::rgb8(0, H, &[])).unwrap_err();
    assert!(matches!(err, CaptureError::EmptyImage { width: 0, .. }));
    assert!(cap.frames().is_empty());
}

#[test]
fn a_second_frame_for_the_same_track_is_refused() {
    let mut cap = Capture::new(&Clock::new());
    cap.frame("scene", Image::rgb8(W, H, &pixels(1))).unwrap();
    let err = cap
        .frame("scene", Image::rgb8(W, H, &pixels(2)))
        .unwrap_err();
    assert_eq!(
        err,
        CaptureError::DuplicateTrack {
            track: "scene".into()
        }
    );
    assert_eq!(cap.frames().len(), 1);
    assert_eq!(cap.frames()[0].data, pixels(1));
}

#[test]
fn a_track_holds_past_frames_each_under_its_own_stamp() {
    let mut cap = Capture::at(300).unwrap();
    cap.frame("scene", Image::rgb8(W, H, &pixels(3))).unwrap();
    for (stamp, value) in [(100, 1), (200, 2)] {
        cap.frame_at("scene", Image::rgb8(W, H, &pixels(value)), stamp)
            .unwrap();
    }
    let again = cap.frame_at("scene", Image::rgb8(W, H, &pixels(9)), 200);
    assert!(matches!(again, Err(CaptureError::DuplicateTrack { .. })));
    let held: Vec<_> = cap.frames().iter().map(|f| f.capture_time_us).collect();
    assert_eq!(held, [300, 100, 200]);
    assert_eq!(cap.frames()[2].data, pixels(2));
}

#[test]
fn state_must_be_a_json_object_and_the_last_one_wins() {
    let mut cap = Capture::new(&Clock::new());
    assert_eq!(cap.captured_state(), None);

    for (value, kind) in [
        (json!(null), "null"),
        (json!(true), "bool"),
        (json!(1.5), "number"),
        (json!("joints"), "string"),
        (json!([1, 2]), "array"),
    ] {
        assert_eq!(
            cap.state(value).unwrap_err(),
            CaptureError::StateNotObject { kind }
        );
    }
    assert_eq!(cap.captured_state(), None);

    cap.state(json!({"gripper": 0.0})).unwrap();
    cap.state(json!({"gripper": 1.0})).unwrap();
    assert_eq!(cap.captured_state(), Some(&json!({"gripper": 1.0})));
}

#[test]
fn a_capture_started_at_a_stamp_gives_it_to_its_frames_and_state() {
    let mut cap = Capture::at(1_234).unwrap();
    assert_eq!(cap.capture_time_us(), 1_234);
    cap.frame("scene", Image::rgb8(W, H, &pixels(1))).unwrap();
    cap.frame_at("wrist", Image::rgb8(W, H, &pixels(2)), 1_200)
        .unwrap();
    cap.state(json!({"gripper": 0.5})).unwrap();
    let stamps: Vec<_> = cap.frames().iter().map(|f| f.capture_time_us).collect();
    assert_eq!(stamps, [1_234, 1_200]);
    assert_eq!(Capture::at(0).unwrap().capture_time_us(), 0);
    assert!(
        Capture::at(-1).is_none(),
        "the robot's clock never reads below zero"
    );
}
