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
            connection.broadcast(model.status());
            settle().await;
        }
    }
    let in_flight = model.in_flight.len();
    model.arrive(&operator, in_flight);
    connection.broadcast(model.status());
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
    // emitted.
    let mut model = Model::default();
    model.emit(&connection, "scene", stamp(1_000_000, 5));
    connection.broadcast(model.actions(0, stamp(1_000_000, 1)));

    let got = wait_for_actions(&joined, 2).await;
    assert!(got[1].frames.is_empty(), "{:?}", got[1].frames.keys());
    assert_eq!(got[1].missing, ["scene"]);

    operator.disconnect().await;
}
