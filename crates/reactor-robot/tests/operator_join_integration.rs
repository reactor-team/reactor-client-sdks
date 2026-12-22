//! An [`Operator`] gets each step's actions joined to the frames of the
//! capture the step observed, and names the watched cameras whose frame it
//! does not have.
//!
//! The runtime is played in-process ([`operator_runtime`]).

#[path = "support/operator_runtime.rs"]
mod operator_runtime;
mod support;

use operator_runtime::*;

/// What the operator's actions callback received, in the order it was called.
type Joined = Arc<Mutex<Vec<JoinedActions>>>;

fn on_actions(operator: &Operator) -> Joined {
    let joined: Joined = Arc::default();
    let sink = joined.clone();
    operator.on_actions(move |actions| sink.lock().unwrap().push(actions));
    joined
}

/// Waits until the actions callback received `count` actions, or fails.
async fn wait_for_actions(joined: &Joined, count: usize) -> Vec<JoinedActions> {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let now = joined.lock().unwrap().clone();
        if now.len() >= count {
            return now;
        }
        assert!(
            Instant::now() < deadline,
            "got {} of {count} actions",
            now.len()
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn actions_are_joined_to_the_frames_of_their_capture_and_name_the_cameras_missing() {
    let (operator, connection, _) = joined().await;
    let joined = on_actions(&operator);
    let mut model = Model::default();
    operator.watch(["scene", "wrist"]).await.unwrap();

    // One capture stamps both cameras alike. Step 4's capture has no wrist
    // frame: it never reaches the operator.
    let mut observed = Vec::new();
    for step in 0..8 {
        let first = 3 * step;
        for n in first..first + 3 {
            model.emit(&connection, "scene", stamp(1_000_000, n));
            if step != 4 {
                model.emit(&connection, "wrist", stamp(1_000_000, n));
            }
        }
        let in_flight = model.in_flight.len();
        model.arrive(&operator, in_flight);
        observed.push(stamp(1_000_000, first + 1));
        connection.broadcast(model.actions(step as u64, observed[step as usize]));
        settle().await;
    }

    // Three seconds of captures later, an actions on the first capture: its
    // frames are too old to be held any more.
    for n in 24..24 + 90 {
        model.emit(&connection, "scene", stamp(1_000_000, n));
        model.emit(&connection, "wrist", stamp(1_000_000, n));
        if n % 15 == 0 {
            let in_flight = model.in_flight.len();
            model.arrive(&operator, in_flight);
        }
    }
    let in_flight = model.in_flight.len();
    model.arrive(&operator, in_flight);
    settle().await;
    connection.broadcast(model.actions(8, observed[0]));

    let got = wait_for_actions(&joined, 9).await;
    // In the order the model sent them.
    let steps: Vec<u64> = got.iter().map(|a| a.actions.step).collect();
    assert_eq!(steps, (0..9).collect::<Vec<_>>());
    for (step, actions) in got[..8].iter().enumerate() {
        let cameras: Vec<&str> = actions.frames.keys().map(String::as_str).collect();
        if step == 4 {
            assert_eq!(cameras, ["scene"], "step {step}");
            assert_eq!(actions.missing, ["wrist"], "step {step}");
        } else {
            assert_eq!(cameras, ["scene", "wrist"], "step {step}");
            assert!(actions.missing.is_empty(), "step {step}");
        }
        for frame in actions.frames.values() {
            assert_eq!(frame.capture_time_us, Some(observed[step]), "step {step}");
            assert_eq!(*frame.data, [7; 12]);
        }
    }
    assert!(got[8].frames.is_empty());
    assert_eq!(got[8].missing, ["scene", "wrist"]);

    operator.disconnect().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn actions_with_nothing_watched_join_nothing_and_miss_nothing() {
    let (operator, connection, _) = joined().await;
    let joined = on_actions(&operator);
    let mut model = Model::default();
    model.emit(&connection, "scene", stamp(1_000_000, 0));
    connection.broadcast(model.actions(0, stamp(1_000_000, 0)));

    let got = wait_for_actions(&joined, 1).await;
    assert!(got[0].frames.is_empty());
    assert!(got[0].missing.is_empty());
    assert_eq!(got[0].actions.capture_time_us, stamp(1_000_000, 0));

    operator.disconnect().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_session_that_starts_over_joins_none_of_the_frames_of_the_one_before() {
    let (operator, connection, _) = joined().await;
    let joined = on_actions(&operator);
    let mut model = Model::default();
    operator.watch(["scene"]).await.unwrap();
    for n in 0..3 {
        model.emit(&connection, "scene", stamp(1_000_000, n));
    }
    model.arrive(&operator, 3);
    connection.broadcast(model.actions(0, stamp(1_000_000, 1)));
    let got = wait_for_actions(&joined, 1).await;
    assert_eq!(got[0].frames.keys().collect::<Vec<_>>(), ["scene"]);

    // The model starts over, and its clock with it: its first step observes
    // a capture stamped as one of the session before, whose frame it never
    // emitted. Its next frame, a later one, shows that frame never comes.
    let mut model = Model::default();
    model.emit(&connection, "scene", stamp(1_000_000, 5));
    connection.broadcast(model.actions(0, stamp(1_000_000, 1)));
    settle().await;
    assert_eq!(joined.lock().unwrap().len(), 1, "held until the view shows");
    model.arrive(&operator, 1);

    let got = wait_for_actions(&joined, 2).await;
    assert!(got[1].frames.is_empty(), "{:?}", got[1].frames.keys());
    assert_eq!(got[1].missing, ["scene"]);

    operator.disconnect().await;
}

/// What the operator's actions and episode callbacks received, in one order:
/// `step N` with the cameras joined and missing, or `started N` / `ended N`.
type Log = Arc<Mutex<Vec<String>>>;

fn log_policy(operator: &Operator) -> Log {
    let log: Log = Arc::default();
    let sink = log.clone();
    operator.on_actions(move |actions| {
        let cameras: Vec<&str> = actions.frames.keys().map(String::as_str).collect();
        sink.lock().unwrap().push(format!(
            "step {} {:?} missing {:?}",
            actions.actions.step, cameras, actions.missing
        ));
    });
    let sink = log.clone();
    operator.on_episode(move |boundary| {
        let line = match boundary {
            reactor_robot::EpisodeMessage::Started(episode) => format!("started {}", episode.id),
            reactor_robot::EpisodeMessage::Ended(ended) => format!("ended {}", ended.id),
        };
        sink.lock().unwrap().push(line);
    });
    log
}

async fn wait_for_log(log: &Log, count: usize) -> Vec<String> {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let now = log.lock().unwrap().clone();
        if now.len() >= count {
            return now;
        }
        assert!(Instant::now() < deadline, "got {now:?}, wanted {count}");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

fn started(id: u64) -> Value {
    json!({"type": "episode_started", "data": {
        "episode_id": id, "task": null, "seed": null, "metadata": {},
    }})
}

fn ended(id: u64) -> Value {
    json!({"type": "episode_ended", "data": {
        "episode_id": id, "result": "aborted", "reason": "end_episode",
        "detail": null, "steps": 1, "duration_ms": 10.0,
    }})
}

#[tokio::test(flavor = "multi_thread")]
async fn actions_that_overtake_the_frame_of_their_capture_wait_for_it_and_join_it() {
    let (operator, connection, _) = joined().await;
    let joined = on_actions(&operator);
    let mut model = Model::default();
    operator.watch(["scene", "wrist"]).await.unwrap();
    // The frames before the capture arrived; the capture's own did not yet.
    for n in 0..3 {
        model.emit(&connection, "scene", stamp(1_000_000, n));
        model.emit(&connection, "wrist", stamp(1_000_000, n));
    }
    model.arrive(&operator, 6);
    model.emit(&connection, "scene", stamp(1_000_000, 3));
    model.emit(&connection, "wrist", stamp(1_000_000, 3));
    connection.broadcast(model.actions(0, stamp(1_000_000, 3)));
    settle().await;
    assert!(
        joined.lock().unwrap().is_empty(),
        "handed over without its frames"
    );

    // The scene frame comes: the wrist one is still on its way.
    model.arrive(&operator, 1);
    settle().await;
    assert!(
        joined.lock().unwrap().is_empty(),
        "handed over without the wrist frame"
    );
    model.arrive(&operator, 1);

    let got = wait_for_actions(&joined, 1).await;
    assert_eq!(got[0].frames.keys().collect::<Vec<_>>(), ["scene", "wrist"]);
    assert!(got[0].missing.is_empty());
    for frame in got[0].frames.values() {
        assert_eq!(frame.capture_time_us, Some(stamp(1_000_000, 3)));
    }
    operator.disconnect().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_later_frame_or_one_with_no_stamp_shows_the_frame_never_comes() {
    let (operator, connection, _) = joined().await;
    let joined = on_actions(&operator);
    let mut model = Model::default();
    operator.watch(["scene", "wrist"]).await.unwrap();
    model.emit(&connection, "scene", stamp(1_000_000, 0));
    model.emit(&connection, "wrist", stamp(1_000_000, 0));
    model.arrive(&operator, 2);

    // Capture 1's scene frame is lost; capture 2's comes instead. The wrist
    // view's next frame carries no stamp.
    connection.broadcast(model.actions(0, stamp(1_000_000, 1)));
    settle().await;
    model.emit(&connection, "scene", stamp(1_000_000, 1));
    model.lose(1);
    model.emit(&connection, "scene", stamp(1_000_000, 2));
    model.arrive(&operator, 1);
    settle().await;
    assert!(
        joined.lock().unwrap().is_empty(),
        "the wrist view showed nothing yet"
    );
    operator.receive_frame("wrist_view", 2, 2, vec![7; 12], &[]);

    let got = wait_for_actions(&joined, 1).await;
    assert!(got[0].frames.is_empty(), "{:?}", got[0].frames.keys());
    assert_eq!(got[0].missing, ["scene", "wrist"]);
    operator.disconnect().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn what_the_model_sent_after_held_actions_waits_behind_them_in_order() {
    let (operator, connection, _) = joined().await;
    let log = log_policy(&operator);
    let mut model = Model::default();
    operator.watch(["scene"]).await.unwrap();
    model.emit(&connection, "scene", stamp(1_000_000, 0));
    model.arrive(&operator, 1);

    connection.broadcast(started(1));
    connection.broadcast(model.actions(0, stamp(1_000_000, 1)));
    connection.broadcast(model.actions(1, stamp(1_000_000, 2)));
    connection.broadcast(ended(1));
    settle().await;
    assert_eq!(*log.lock().unwrap(), ["started 1"]);

    // Capture 1's frame joins step 0; step 1 waits for capture 2's.
    model.emit(&connection, "scene", stamp(1_000_000, 1));
    model.arrive(&operator, 1);
    settle().await;
    assert_eq!(
        *log.lock().unwrap(),
        ["started 1", r#"step 0 ["scene"] missing []"#]
    );
    model.emit(&connection, "scene", stamp(1_000_000, 2));
    model.arrive(&operator, 1);

    let got = wait_for_log(&log, 4).await;
    assert_eq!(
        got,
        [
            "started 1",
            r#"step 0 ["scene"] missing []"#,
            r#"step 1 ["scene"] missing []"#,
            "ended 1",
        ]
    );
    operator.disconnect().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_view_no_longer_watched_and_a_disconnect_hand_over_what_waits() {
    let (operator, connection, _) = joined().await;
    let log = log_policy(&operator);
    let model = Model::default();
    operator.watch(["scene", "wrist"]).await.unwrap();

    connection.broadcast(model.actions(0, stamp(1_000_000, 0)));
    settle().await;
    assert!(log.lock().unwrap().is_empty());
    // The wrist view goes: the actions still wait for the scene view.
    operator.watch(["scene"]).await.unwrap();
    settle().await;
    assert!(log.lock().unwrap().is_empty());
    operator.watch(Vec::<String>::new()).await.unwrap();
    let got = wait_for_log(&log, 1).await;
    assert_eq!(got, [r#"step 0 [] missing ["scene", "wrist"]"#]);

    operator.watch(["scene"]).await.unwrap();
    connection.broadcast(model.actions(1, stamp(1_000_000, 1)));
    settle().await;
    assert_eq!(log.lock().unwrap().len(), 1);
    operator.disconnect().await;
    let got = wait_for_log(&log, 2).await;
    assert_eq!(got[1], r#"step 1 [] missing ["scene"]"#);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_view_that_shows_no_frame_holds_a_bounded_number_of_events() {
    let (operator, connection, _) = joined().await;
    let log = log_policy(&operator);
    let model = Model::default();
    operator.watch(["scene"]).await.unwrap();

    // The scene view shows no frame: each actions waits for it, up to the
    // bound. Past it, the oldest go without it.
    let limit = reactor_robot::ACTIONS_DELIVERY_QUEUE as u64;
    for step in 0..limit {
        connection.broadcast(model.actions(step, stamp(1_000_000, step as i64)));
    }
    settle().await;
    assert!(log.lock().unwrap().is_empty());
    connection.broadcast(model.actions(limit, stamp(1_000_000, limit as i64)));
    connection.broadcast(model.actions(limit + 1, stamp(1_000_000, limit as i64 + 1)));

    let got = wait_for_log(&log, 2).await;
    assert_eq!(
        got,
        [
            r#"step 0 [] missing ["scene"]"#,
            r#"step 1 [] missing ["scene"]"#,
        ]
    );
    settle().await;
    assert_eq!(log.lock().unwrap().len(), 2);
    operator.disconnect().await;
}
