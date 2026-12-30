//! The playback contract: row `i` of a chunk is due at
//! `capture_time_us + i * dt_ms` on the robot's clock, late rows are skipped
//! and counted, a newer chunk replaces the rows of the one playing, and an
//! older step is ignored.
//!
//! Most tests drive a [`Playback`] on a fake clock the test moves by hand,
//! so every due time is exact. The last ones run an [`Executor`] on the
//! robot's clock, as `Robot::execute` does.

use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use reactor_robot::{
    due_us, ActionRow, Actions, Clock, Executor, Next, Offer, Playback, PlaybackStats, RowOutcome,
};
use serde_json::json;

/// A clock the test sets by hand, in microseconds.
#[derive(Default)]
struct FakeClock {
    now_us: i64,
}

impl FakeClock {
    fn at(now_us: i64) -> Self {
        Self { now_us }
    }

    fn advance_ms(&mut self, ms: i64) {
        self.now_us += ms * 1000;
    }

    /// What `playback` plays now, if anything.
    fn play(&self, playback: &mut Playback) -> Option<ActionRow> {
        match playback.next(self.now_us) {
            Next::Play(row) => Some(row),
            _ => None,
        }
    }
}

/// The actions of `step`, captured at `capture_time_us`, with `rows` rows
/// `dt_ms` apart: row `i` holds `[step, i]`.
fn chunk(step: u64, capture_time_us: i64, rows: usize, dt_ms: f64) -> Actions {
    let rows: Vec<_> = (0..rows).map(|i| json!([step as f64, i as f64])).collect();
    Actions::parse(&json!({
        "step": step,
        "capture_time_us": capture_time_us,
        "chunk": rows,
        "dt_ms": dt_ms,
        "names": ["j0", "j1"],
        "generate_ms": 1.0,
        "observation_age_ms": 1.0,
    }))
    .unwrap()
}

#[test]
fn row_i_is_due_at_the_capture_plus_i_times_dt() {
    let actions = chunk(0, 1_000_000, 4, 20.0);
    assert_eq!(due_us(&actions, 0), 1_000_000);
    assert_eq!(due_us(&actions, 1), 1_020_000);
    assert_eq!(due_us(&actions, 3), 1_060_000);
    // A dt that is not a whole number of microseconds rounds to the nearest.
    let actions = chunk(0, 0, 4, 33.3333);
    assert_eq!(due_us(&actions, 3), 100_000);
}

#[test]
fn each_row_plays_at_its_due_time_and_not_before() {
    let mut playback = Playback::new();
    let mut clock = FakeClock::at(1_000_000);
    assert_eq!(
        playback.offer(chunk(0, 1_000_000, 3, 20.0)),
        Offer::Queued { replaced: 0 }
    );

    let row = clock
        .play(&mut playback)
        .expect("row 0 is due at the capture");
    assert_eq!((row.step(), row.index, row.due_us), (0, 0, 1_000_000));
    assert_eq!(row.values(), [0.0, 0.0]);
    assert_eq!(
        row.actions.names.as_deref(),
        Some(&["j0".to_string(), "j1".to_string()][..])
    );
    // Played once: the next row is not due yet.
    assert_eq!(playback.next(clock.now_us), Next::Wait(1_020_000));

    clock.advance_ms(19);
    assert_eq!(playback.next(clock.now_us), Next::Wait(1_020_000));
    clock.advance_ms(1);
    assert_eq!(clock.play(&mut playback).unwrap().index, 1);
    clock.advance_ms(25);
    assert_eq!(clock.play(&mut playback).unwrap().index, 2);
    assert_eq!(playback.next(clock.now_us), Next::Idle);
    assert_eq!(playback.queued(), 0);
    assert_eq!(
        playback.stats(),
        PlaybackStats {
            chunks: 1,
            played: 3,
            ..PlaybackStats::default()
        }
    );
}

#[test]
fn rows_whose_time_passed_are_skipped_and_counted() {
    let mut playback = Playback::new();
    // The chunk arrives 45 ms after its capture: rows 0 (0-20 ms) and 1
    // (20-40 ms) are over, row 2 (40-60 ms) is the one whose time it is.
    let clock = FakeClock::at(1_045_000);
    playback.offer(chunk(0, 1_000_000, 5, 20.0));
    let row = clock.play(&mut playback).unwrap();
    assert_eq!((row.index, row.due_us), (2, 1_040_000));
    assert_eq!(playback.stats().late, 2);
    assert_eq!(playback.queued(), 2);

    // A player that fell behind skips every row whose time passed, and plays
    // the one whose time it is.
    let clock = FakeClock::at(1_085_000);
    assert_eq!(clock.play(&mut playback).unwrap().index, 4);
    assert_eq!(playback.stats().late, 3);
    assert_eq!(playback.stats().played, 2);
}

#[test]
fn a_row_exactly_at_the_next_rows_time_is_late() {
    let mut playback = Playback::new();
    playback.offer(chunk(0, 0, 3, 10.0));
    let row = FakeClock::at(10_000).play(&mut playback).unwrap();
    assert_eq!(row.index, 1);
    assert_eq!(playback.stats().late, 1);
}

#[test]
fn the_last_row_owns_dt_and_is_late_after_it() {
    let mut playback = Playback::new();
    playback.offer(chunk(0, 0, 2, 10.0));
    // Row 1 is due at 10 ms and owns 10-20 ms.
    assert_eq!(FakeClock::at(19_999).play(&mut playback).unwrap().index, 1);

    let mut playback = Playback::new();
    playback.offer(chunk(0, 0, 2, 10.0));
    assert_eq!(playback.next(20_000), Next::Idle);
    assert_eq!(playback.stats().late, 2);
    assert_eq!(playback.stats().played, 0);
}

#[test]
fn a_newer_chunk_replaces_the_rows_not_played_yet() {
    let mut playback = Playback::new();
    let mut clock = FakeClock::at(0);
    playback.offer(chunk(0, 0, 5, 20.0));
    assert_eq!(clock.play(&mut playback).unwrap().index, 0);
    clock.advance_ms(20);
    assert_eq!(clock.play(&mut playback).unwrap().index, 1);

    // Step 1 was captured at 33 ms and arrives at 50 ms: rows 2 to 4 of step
    // 0 never play, and step 1 plays from its row whose time it is.
    clock.advance_ms(30);
    assert_eq!(
        playback.offer(chunk(1, 33_000, 5, 20.0)),
        Offer::Queued { replaced: 3 }
    );
    let row = clock.play(&mut playback).unwrap();
    assert_eq!((row.step(), row.index, row.due_us), (1, 0, 33_000));
    assert_eq!(row.values(), [1.0, 0.0]);
    clock.advance_ms(3);
    assert_eq!(clock.play(&mut playback).unwrap().index, 1);

    let stats = playback.stats();
    assert_eq!((stats.chunks, stats.replaced, stats.played), (2, 3, 4));
    assert_eq!(playback.newest_step(), Some(1));
}

#[test]
fn a_newer_chunk_drops_the_rest_of_the_one_before_even_its_late_rows() {
    let mut playback = Playback::new();
    playback.offer(chunk(0, 0, 4, 20.0));
    // Nothing of step 0 was reached: all four rows are replaced, none late.
    assert_eq!(
        playback.offer(chunk(2, 70_000, 2, 20.0)),
        Offer::Queued { replaced: 4 }
    );
    assert_eq!(
        playback.next(75_000),
        Next::Play(ActionRow {
            actions: Arc::new(chunk(2, 70_000, 2, 20.0)),
            index: 0,
            due_us: 70_000,
        })
    );
    assert_eq!(playback.stats().late, 0);
}

#[test]
fn an_older_or_repeated_step_is_ignored_and_counted() {
    let mut playback = Playback::new();
    let clock = FakeClock::at(0);
    playback.offer(chunk(5, 0, 3, 20.0));
    assert_eq!(
        playback.offer(chunk(4, 0, 3, 20.0)),
        Offer::Stale { newest_step: 5 }
    );
    assert_eq!(
        playback.offer(chunk(5, 0, 3, 20.0)),
        Offer::Stale { newest_step: 5 }
    );
    // The chunk playing is untouched.
    assert_eq!(playback.queued(), 3);
    let row = clock.play(&mut playback).unwrap();
    assert_eq!(row.step(), 5);

    // Stale even once the newest chunk played out.
    assert_eq!(playback.next(1_000_000), Next::Idle);
    assert_eq!(
        playback.offer(chunk(3, 900_000, 3, 20.0)),
        Offer::Stale { newest_step: 5 }
    );
    let stats = playback.stats();
    assert_eq!((stats.chunks, stats.stale, stats.replaced), (1, 3, 0));
}

#[test]
fn clear_drops_the_queue_and_forgets_the_steps() {
    let mut playback = Playback::new();
    playback.offer(chunk(9, 0, 4, 20.0));
    FakeClock::at(0).play(&mut playback).unwrap();
    assert_eq!(playback.clear(), 3);
    assert_eq!(playback.next(0), Next::Idle);
    assert_eq!(playback.newest_step(), None);
    // A new session counts its steps from 0 again.
    assert_eq!(
        playback.offer(chunk(0, 100_000, 2, 20.0)),
        Offer::Queued { replaced: 0 }
    );
    assert_eq!(playback.stats().cleared, 3);
}

#[test]
fn a_row_that_fails_after_a_newer_chunk_arrived_still_counts_as_failed() {
    let mut playback = Playback::new();
    playback.offer(chunk(1, 0, 3, 20.0));
    let Next::Play(row) = playback.next(0) else {
        panic!("row 0 is due");
    };
    // A newer chunk arrives while the callback of row 0 runs, then it fails.
    playback.offer(chunk(2, 10_000, 3, 20.0));
    playback.fail(&row);
    let stats = playback.stats();
    assert_eq!((stats.played, stats.failed), (0, 1));
}

#[test]
fn nothing_queued_is_idle() {
    let mut playback = Playback::new();
    assert_eq!(playback.next(0), Next::Idle);
    assert_eq!(playback.queued(), 0);
    assert_eq!(playback.newest_step(), None);
}

/// Waits up to 5 s for `done`.
fn wait_for(what: &str, done: impl Fn() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(5);
    while !done() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        thread::sleep(Duration::from_millis(1));
    }
}

#[test]
fn the_executor_plays_each_row_on_the_robot_clock_in_order_on_its_own_thread() {
    let clock = Clock::new();
    let played = Arc::new(Mutex::new(Vec::new()));
    let seen = Arc::clone(&played);
    let executor = Executor::start(
        clock,
        Arc::new(move |row: ActionRow| {
            seen.lock().unwrap().push((
                row.index,
                row.due_us,
                clock.now_us(),
                thread::current().id(),
            ));
            RowOutcome::Played
        }),
    );

    // Captured 50 ms ahead, so every row is still to come.
    let capture = clock.now_us() + 50_000;
    assert_eq!(
        executor.offer(chunk(0, capture, 4, 20.0)),
        Offer::Queued { replaced: 0 }
    );
    wait_for("every row", || {
        executor.stats().played + executor.stats().late == 4
    });

    let played = played.lock().unwrap().clone();
    assert!(!played.is_empty());
    let indices: Vec<_> = played.iter().map(|p| p.0).collect();
    assert!(indices.windows(2).all(|w| w[0] < w[1]), "{indices:?}");
    for (index, due, at, thread_id) in &played {
        assert_eq!(*due, capture + *index as i64 * 20_000);
        assert!(at >= due, "row {index} played {} us early", due - at);
        assert_ne!(*thread_id, thread::current().id());
    }
}

#[test]
fn the_executor_switches_to_a_newer_chunk_and_survives_a_panicking_callback() {
    let clock = Clock::new();
    let played = Arc::new(Mutex::new(Vec::new()));
    let seen = Arc::clone(&played);
    let executor = Executor::start(
        clock,
        Arc::new(move |row: ActionRow| {
            seen.lock().unwrap().push((row.step(), row.index));
            if row.step() == 1 && row.index == 0 {
                panic!("the robot refused the row");
            }
            RowOutcome::Played
        }),
    );

    // Step 0 starts in 1 s: it never plays, as step 1 replaces it.
    let now = clock.now_us();
    executor.offer(chunk(0, now + 1_000_000, 3, 20.0));
    assert_eq!(
        executor.offer(chunk(1, now, 2, 30.0)),
        Offer::Queued { replaced: 3 }
    );
    assert_eq!(
        executor.offer(chunk(0, now, 2, 30.0)),
        Offer::Stale { newest_step: 1 }
    );
    wait_for("step 1", || {
        let stats = executor.stats();
        stats.played + stats.late + stats.failed == 2
    });
    let played = played.lock().unwrap().clone();
    assert!(played.iter().all(|(step, _)| *step == 1), "{played:?}");
    // The panic lost row 0 only, counted as failed: row 1 is still handed
    // on, unless its time passed first.
    let stats = executor.stats();
    assert_eq!(stats.failed, 1);
    assert_eq!((stats.played + stats.failed) as usize, played.len());

    assert_eq!(executor.clear(), 0);
    drop(executor);
}

#[test]
fn a_chunk_offered_as_soon_as_the_executor_starts_has_its_due_row_handed_on() {
    let clock = Clock::new();
    let played = Arc::new(Mutex::new(Vec::new()));
    let seen = Arc::clone(&played);
    let executor = Executor::start(
        clock,
        Arc::new(move |row: ActionRow| {
            seen.lock().unwrap().push(row.index);
            RowOutcome::Played
        }),
    );
    // Row 0 is due at once and owns a whole second, so it is never late.
    executor.offer(chunk(0, clock.now_us(), 1, 1000.0));
    // The row is counted as played before its callback returns, so wait for
    // what the callback saw rather than for the count.
    wait_for("row 0", || !played.lock().unwrap().is_empty());
    assert_eq!(*played.lock().unwrap(), [0]);
    assert_eq!(executor.stats().played, 1);
}

#[test]
fn a_halt_drops_the_rows_left_and_refuses_every_chunk_until_the_resume() {
    let mut playback = Playback::new();
    let mut clock = FakeClock::at(1_000_000);
    playback.offer(chunk(4, 1_000_000, 5, 20.0));
    assert_eq!(clock.play(&mut playback).unwrap().index, 0);

    assert_eq!(playback.halt(), 4);
    assert!(playback.is_halted());
    clock.advance_ms(20);
    assert_eq!(playback.next(clock.now_us), Next::Idle);
    assert_eq!(playback.queued(), 0);
    // A newer chunk, one of a fresh capture too, plays no row either.
    assert_eq!(
        playback.offer(chunk(5, clock.now_us, 5, 20.0)),
        Offer::Refused
    );
    assert_eq!(playback.next(clock.now_us), Next::Idle);
    // Halting again changes nothing.
    assert_eq!(playback.halt(), 0);
    assert_eq!(
        playback.stats(),
        PlaybackStats {
            chunks: 1,
            played: 1,
            cleared: 4,
            refused: 1,
            ..PlaybackStats::default()
        }
    );
}

#[test]
fn after_the_resume_only_a_chunk_of_a_capture_taken_since_plays() {
    let mut playback = Playback::new();
    let mut clock = FakeClock::at(1_000_000);
    assert!(!playback.resume(clock.now_us), "it was not halted");
    playback.offer(chunk(4, 1_000_000, 50, 20.0));
    playback.halt();
    clock.advance_ms(100);
    assert!(playback.resume(clock.now_us));
    assert!(!playback.is_halted());

    // What the halt dropped does not come back, though its rows are due.
    assert_eq!(playback.next(clock.now_us), Next::Idle);
    assert_eq!(
        playback.offer(chunk(4, clock.now_us, 5, 20.0)),
        Offer::Stale { newest_step: 4 }
    );
    // On its way since before the resume: the robot may have been moved.
    clock.advance_ms(30);
    assert_eq!(
        playback.offer(chunk(5, clock.now_us - 30_001, 50, 20.0)),
        Offer::Refused
    );
    assert_eq!(playback.next(clock.now_us), Next::Idle);
    // The capture of the very time of the resume is since the resume.
    assert_eq!(
        playback.offer(chunk(6, clock.now_us - 30_000, 5, 20.0)),
        Offer::Queued { replaced: 0 }
    );
    assert_eq!(clock.play(&mut playback).unwrap().step(), 6);
    // From then on the step alone decides, as before the halt.
    assert_eq!(
        playback.offer(chunk(7, clock.now_us - 40_000, 5, 20.0)),
        Offer::Queued { replaced: 3 }
    );
    assert_eq!(playback.stats().refused, 1);
}

#[test]
fn a_cleared_playback_stays_halted() {
    let mut playback = Playback::new();
    playback.offer(chunk(4, 0, 5, 20.0));
    playback.halt();
    // The session is lost, and another starts: its steps count from 0.
    playback.clear();
    assert!(playback.is_halted());
    assert_eq!(playback.offer(chunk(0, 0, 5, 20.0)), Offer::Refused);
    playback.clear();
    assert!(playback.resume(1_000));
    assert_eq!(playback.take_done(), None, "the step is of a session gone");
    assert_eq!(playback.offer(chunk(0, 999, 5, 20.0)), Offer::Refused);
    assert_eq!(
        playback.offer(chunk(1, 1_000, 5, 20.0)),
        Offer::Queued { replaced: 0 }
    );
}

/// The `(step, index)` of each row played.
type Rows = Arc<Mutex<Vec<(u64, usize)>>>;

/// An executor whose callback records each row.
fn recording(clock: Clock) -> (Executor, Rows) {
    let rows = Arc::new(Mutex::new(Vec::new()));
    let seen = Arc::clone(&rows);
    let executor = Executor::start(
        clock,
        Arc::new(move |row: ActionRow| {
            seen.lock().unwrap().push((row.step(), row.index));
            RowOutcome::Played
        }),
    );
    (executor, rows)
}

#[test]
fn no_row_reaches_the_callback_once_a_halted_executor_is_quiet() {
    let clock = Clock::new();
    let (executor, rows) = recording(clock);
    // Rows 1 ms apart for 10 s: some are always due.
    executor.offer(chunk(0, clock.now_us(), 10_000, 1.0));
    wait_for("some rows", || rows.lock().unwrap().len() > 5);

    assert!(executor.halt() > 0);
    assert!(executor.wait_quiet(None));
    let played = rows.lock().unwrap().len();
    executor.offer(chunk(1, clock.now_us(), 10_000, 1.0));
    thread::sleep(Duration::from_millis(50));
    assert_eq!(rows.lock().unwrap().len(), played);

    let resumed_us = clock.now_us();
    assert!(executor.resume(resumed_us));
    thread::sleep(Duration::from_millis(20));
    assert_eq!(rows.lock().unwrap().len(), played, "nothing comes back");
    executor.offer(chunk(2, clock.now_us(), 10_000, 1.0));
    wait_for("the rows after the resume", || {
        rows.lock().unwrap().len() > played
    });
    assert_eq!(rows.lock().unwrap()[played].0, 2);
}

#[test]
fn waiting_for_quiet_lasts_as_long_as_the_row_in_flight_or_the_timeout() {
    let clock = Clock::new();
    let (started_tx, started) = std::sync::mpsc::channel();
    let (release, released) = std::sync::mpsc::channel::<()>();
    let released = Mutex::new(released);
    let executor = Arc::new(Executor::start(
        clock,
        Arc::new(move |_| {
            started_tx.send(()).unwrap();
            let _ = released.lock().unwrap().recv();
            RowOutcome::Played
        }),
    ));
    assert!(executor.wait_quiet(Some(Duration::ZERO)), "nothing plays");
    executor.offer(chunk(0, clock.now_us(), 10_000, 1.0));
    started.recv_timeout(Duration::from_secs(5)).unwrap();

    executor.halt();
    assert!(!executor.wait_quiet(Some(Duration::ZERO)));
    let asked = Instant::now();
    assert!(!executor.wait_quiet(Some(Duration::from_millis(30))));
    assert!(asked.elapsed() >= Duration::from_millis(30));

    let waiting = Arc::clone(&executor);
    let waited = thread::spawn(move || waiting.wait_quiet(Some(Duration::from_secs(5))));
    release.send(()).unwrap();
    assert!(waited.join().unwrap());
    // The row in flight was the last.
    assert!(started.recv_timeout(Duration::from_millis(30)).is_err());
}

#[test]
fn a_callback_that_halts_from_its_row_plays_no_other_and_never_waits_for_itself() {
    let clock = Clock::new();
    let slot: Arc<Mutex<Option<Arc<Executor>>>> = Arc::default();
    let rows = Arc::new(Mutex::new(Vec::new()));
    let (halting, seen) = (Arc::clone(&slot), Arc::clone(&rows));
    let executor = Arc::new(Executor::start(
        clock,
        Arc::new(move |row: ActionRow| {
            let mut seen = seen.lock().unwrap();
            seen.push(row.index);
            if seen.len() < 3 {
                return RowOutcome::Played;
            }
            let executor = halting.lock().unwrap().clone().unwrap();
            executor.halt();
            assert!(!executor.wait_quiet(None), "its own row is in flight");
            RowOutcome::Failed
        }),
    ));
    *slot.lock().unwrap() = Some(Arc::clone(&executor));
    executor.offer(chunk(0, clock.now_us(), 10_000, 1.0));
    wait_for("the third row", || rows.lock().unwrap().len() == 3);
    assert!(executor.wait_quiet(Some(Duration::from_secs(5))));
    thread::sleep(Duration::from_millis(30));
    assert_eq!(rows.lock().unwrap().len(), 3);
    assert_eq!(executor.stats().failed, 1);
    slot.lock().unwrap().take();
}
