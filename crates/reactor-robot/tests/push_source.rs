//! A push source: the driver pushes frames with their stamps, from any
//! thread; each capture takes the newest, once, while it is fresh, and keeps
//! the frame's own stamp. A stale frame and a read with nothing new are
//! misses, and a frame is never sent twice.

use std::ops::ControlFlow;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use reactor_robot::run;
use reactor_robot::sources::{self, PushError, PushStats, DEFAULT_PUSH_MAX_AGE_MS};
use reactor_robot::{Capture, Clock, Image, PixelFormat, Readers};

/// A 2x2 RGB8 image of one value.
fn pixels(value: u8) -> Vec<u8> {
    vec![value; 12]
}

fn image(data: &[u8]) -> Image<'_> {
    Image::rgb8(2, 2, data)
}

/// A stamp `age_us` ago on the robot's clock, once the clock has run that
/// long: it starts near zero with the process.
fn stamp_ago(age_us: i64) -> i64 {
    let clock = Clock::new();
    while clock.now_us() <= age_us {
        thread::sleep(Duration::from_millis(1));
    }
    clock.now_us() - age_us
}

#[test]
fn a_capture_takes_the_newest_frame_with_its_own_stamp() {
    let source = sources::push();
    let now = stamp_ago(1);
    source.push(image(&pixels(1)), now - 1).unwrap();
    source.push(image(&pixels(2)), now).unwrap();

    let frame = source.take().expect("a fresh frame waits");
    assert_eq!(frame.data, pixels(2));
    assert_eq!(frame.capture_time_us, Some(now));
    assert_eq!((frame.width, frame.height), (2, 2));
    assert_eq!(frame.format, PixelFormat::Rgb8);
    assert_eq!(
        source.stats(),
        PushStats {
            pushed: 2,
            overwritten: 1,
            taken: 1,
            ..PushStats::default()
        }
    );
}

#[test]
fn a_frame_taken_is_never_sent_again_and_the_read_after_it_misses() {
    let source = sources::push();
    source
        .push(image(&pixels(1)), Clock::new().now_us())
        .unwrap();
    assert!(source.take().is_some());
    assert!(source.take().is_none(), "the same frame never goes twice");
    assert!(source.take().is_none());
    let stats = source.stats();
    assert_eq!(stats.taken, 1);
    assert_eq!(stats.empty, 2);
    assert_eq!(stats.misses(), 2);
}

#[test]
fn a_frame_older_than_max_age_is_a_miss_and_is_thrown_away() {
    let source = sources::push().max_age_ms(20);
    assert_eq!(source.max_age(), 20);
    let old = stamp_ago(50_000);
    source.push(image(&pixels(1)), old).unwrap();

    assert!(source.take().is_none(), "a stale frame is not sent");
    assert!(source.take().is_none(), "nor kept for the next read");
    let stats = source.stats();
    assert_eq!(stats.stale, 1);
    assert_eq!(stats.empty, 1);
    assert_eq!(stats.taken, 0);
    assert_eq!(stats.misses(), 2);
}

#[test]
fn a_frame_ages_while_it_waits() {
    let source = sources::push().max_age_ms(10);
    source
        .push(image(&pixels(1)), Clock::new().now_us())
        .unwrap();
    thread::sleep(Duration::from_millis(30));
    assert!(source.take().is_none());
    assert_eq!(source.stats().stale, 1);
}

#[test]
fn the_default_max_age_keeps_a_recent_frame() {
    let source = sources::push();
    assert_eq!(source.max_age(), DEFAULT_PUSH_MAX_AGE_MS);
    let stamp = stamp_ago(10_000);
    source.push(image(&pixels(1)), stamp).unwrap();
    assert_eq!(source.take().unwrap().capture_time_us, Some(stamp));
}

#[test]
fn a_stamp_not_newer_than_the_newest_is_refused_even_once_taken() {
    let source = sources::push();
    // At least 1, so `now - 1` is a valid stamp even on a clock that just
    // started, as the process clock of this test binary may have.
    let now = Clock::new().now_us().max(1);
    source.push(image(&pixels(1)), now).unwrap();
    assert_eq!(
        source.push(image(&pixels(2)), now),
        Err(PushError::NotNewer {
            capture_time_us: now,
            newest_us: now,
        })
    );
    assert_eq!(source.take().unwrap().data, pixels(1));
    assert!(matches!(
        source.push(image(&pixels(3)), now - 1),
        Err(PushError::NotNewer { .. })
    ));
    assert!(source.take().is_none(), "nothing older comes back");
    let stats = source.stats();
    assert_eq!((stats.pushed, stats.refused), (1, 2));
}

#[test]
fn a_malformed_frame_is_refused_and_leaves_the_source_as_it_was() {
    let source = sources::push();
    let now = Clock::new().now_us();
    assert!(matches!(
        source.push(Image::rgb8(0, 2, &[]), now),
        Err(PushError::EmptyImage {
            width: 0,
            height: 2
        })
    ));
    assert!(matches!(
        source.push(Image::rgb8(2, 2, &[0; 11]), now),
        Err(PushError::WrongBufferSize {
            expected: 12,
            actual: 11,
            ..
        })
    ));
    assert_eq!(
        source.push(image(&pixels(1)), -1),
        Err(PushError::NegativeStamp {
            capture_time_us: -1
        })
    );
    assert!(source.take().is_none());
    // None of the refused stamps counts as the newest.
    source.push(image(&pixels(1)), now).unwrap();
    assert!(source.take().is_some());
    assert_eq!(source.stats().refused, 3);
}

#[test]
fn the_driver_may_reuse_its_buffer_once_push_returns() {
    let source = sources::push();
    let mut buffer = pixels(1);
    source.push(image(&buffer), Clock::new().now_us()).unwrap();
    buffer.fill(9);
    assert_eq!(source.take().unwrap().data, pixels(1));
}

#[test]
fn clones_share_the_frames() {
    let driver = sources::push();
    let mut reader = driver.reader();
    driver
        .push(image(&pixels(4)), Clock::new().now_us())
        .unwrap();
    assert_eq!(reader().unwrap().data, pixels(4));
    assert!(reader().is_none());
    assert_eq!(driver.stats().taken, 1);
}

/// The managed loop reads a push source fed from a driver thread: every
/// capture holds a frame the driver pushed, under that frame's stamp, no
/// frame twice, and the stamps only move forward.
#[test]
fn the_managed_loop_sends_each_pushed_frame_at_most_once_with_its_stamp() {
    let source = sources::push();
    let clock = Clock::new();
    let pushed = Arc::new(Mutex::new(Vec::new()));
    let driver = {
        let source = source.clone();
        let pushed = Arc::clone(&pushed);
        thread::spawn(move || {
            let deadline = Instant::now() + Duration::from_millis(400);
            let mut value = 0u8;
            while Instant::now() < deadline {
                let stamp = clock.now_us();
                if source.push(image(&pixels(value)), stamp).is_ok() {
                    pushed.lock().unwrap().push((stamp, value));
                    value = value.wrapping_add(1);
                }
                thread::sleep(Duration::from_millis(3));
            }
        })
    };

    let mut readers = Readers::new();
    readers.camera("scene", source.reader());
    let captures: Arc<Mutex<Vec<Capture>>> = Arc::default();
    let sink = Arc::clone(&captures);
    let handle = run::start(&readers, 50.0, clock, move |capture| {
        sink.lock().unwrap().push(capture);
        ControlFlow::Continue(true)
    })
    .unwrap();
    driver.join().unwrap();
    handle.stop();
    let stats = handle.wait();

    let captures = captures.lock().unwrap();
    let pushed = pushed.lock().unwrap();
    assert!(captures.len() >= 5, "got {} captures", captures.len());
    let mut stamps = Vec::new();
    for capture in captures.iter() {
        let frame = &capture.frames()[0];
        assert_eq!(frame.track, "scene");
        let (_, value) = pushed
            .iter()
            .find(|(stamp, _)| *stamp == frame.capture_time_us)
            .expect("every frame sent is one the driver pushed, under its stamp");
        assert_eq!(frame.data, pixels(*value));
        stamps.push(frame.capture_time_us);
    }
    assert!(
        stamps.windows(2).all(|w| w[0] < w[1]),
        "no frame goes twice, and stamps move forward: {stamps:?}"
    );
    // A read the tick gave up on as late took its frame all the same.
    let source_stats = source.stats();
    assert_eq!(stats.readers[0].read, captures.len() as u64);
    assert_eq!(
        source_stats.taken + source_stats.misses(),
        stats.readers[0].read + stats.readers[0].empty + stats.readers[0].late
    );
}

/// Once the driver stops, every read misses: the loop's ticks go empty
/// rather than send the last frame again.
#[test]
fn a_silent_driver_leaves_the_ticks_empty() {
    let source = sources::push().max_age_ms(1_000);
    source
        .push(image(&pixels(1)), Clock::new().now_us())
        .unwrap();
    let mut readers = Readers::new();
    readers.camera("scene", source.reader());
    let captures: Arc<Mutex<Vec<Capture>>> = Arc::default();
    let sink = Arc::clone(&captures);
    let handle = run::start(&readers, 100.0, Clock::new(), move |capture| {
        sink.lock().unwrap().push(capture);
        ControlFlow::Continue(true)
    })
    .unwrap();
    let deadline = Instant::now() + Duration::from_secs(10);
    while handle.stats().ticks < 5 {
        assert!(Instant::now() < deadline, "the run must keep ticking");
        thread::sleep(Duration::from_millis(5));
    }
    handle.stop();
    let stats = handle.wait();
    assert_eq!(captures.lock().unwrap().len(), 1);
    assert_eq!(stats.sent, 1);
    assert_eq!(stats.empty_ticks, stats.ticks - 1);
    assert_eq!(source.stats().empty, stats.ticks - 1);
}

#[test]
fn a_future_stamp_is_refused_and_the_next_valid_frame_is_taken() {
    let source = sources::push();
    let now = Clock::new().now_us();

    let refused = source.push(image(&pixels(1)), i64::MAX);
    assert!(
        matches!(refused, Err(PushError::FutureStamp { capture_time_us: i64::MAX, now_us }) if now_us >= now),
        "{refused:?}"
    );
    // The refused frame is not the newest: a valid one after it is taken.
    let valid = Clock::new().now_us();
    source.push(image(&pixels(2)), valid).unwrap();
    let frame = source.take().expect("the valid frame waits");
    assert_eq!(frame.data, pixels(2));
    assert_eq!(frame.capture_time_us, Some(valid));
    let stats = source.stats();
    assert_eq!((stats.pushed, stats.refused, stats.taken), (1, 1, 1));
}
