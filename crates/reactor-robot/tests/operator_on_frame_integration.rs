//! An [`Operator`] watching a camera's view gets each frame with the stamp of
//! the capture it shows, and nothing of what it does not watch; and joins a
//! session in the generation mode the session runs in.
//!
//! The runtime is played in-process ([`operator_runtime`]).

#[path = "support/operator_runtime.rs"]
mod operator_runtime;
mod support;

use operator_runtime::*;

#[tokio::test(flavor = "multi_thread")]
async fn frames_of_a_watched_view_arrive_with_their_stamps_and_unwatched_tracks_deliver_nothing() {
    let (operator, connection, received) = joined().await;
    let mut model = Model::default();

    // The session ran a while before the operator watched anything.
    for n in 0..100 {
        model.emit(&connection, "scene", stamp(1_000_000, n));
        model.emit(&connection, "wrist", stamp(2_000_000, n));
    }
    assert!(model.in_flight.is_empty());

    let watched = operator.watch(["scene", "main_video"]).await.unwrap();
    assert_eq!(watched, ["main_video", "scene_view"]);

    let mut arrived = Vec::new();
    let mut other_output = 0;
    for step in 0..20 {
        // Three frames of each camera per step, every one stamped.
        let first = 100 + 3 * step;
        for n in first..first + 3 {
            model.emit(&connection, "scene", stamp(1_000_000, n));
            model.emit(&connection, "wrist", stamp(2_000_000, n));
        }
        let in_flight = model.in_flight.len();
        arrived.extend(model.arrive(&operator, in_flight));
        operator.receive_frame("main_video", 2, 2, vec![7; 12], &[]);
        other_output += 1;
        // Each step's frames reach the callback before the next step's: all
        // of them at once would be more than the delivery queue holds, and a
        // full queue drops its oldest frame.
        wait_for(&received, arrived.len() + other_output).await;
    }

    let got = wait_for(&received, arrived.len() + other_output).await;
    let scene: Vec<Option<i64>> = got
        .iter()
        .filter(|(track, _)| track == "scene")
        .map(|(_, stamp)| *stamp)
        .collect();
    // Every frame received, each with the stamp of the frame the model
    // emitted, in order: increasing.
    assert_eq!(scene, arrived.iter().copied().map(Some).collect::<Vec<_>>());
    assert!(arrived.windows(2).all(|w| w[0] < w[1]));
    // Another output by its own name, with no stamp.
    let main_video: Vec<&Option<i64>> = got
        .iter()
        .filter(|(track, _)| track == "main_video")
        .map(|(_, stamp)| stamp)
        .collect();
    assert_eq!(main_video.len(), other_output);
    assert!(main_video.iter().all(|s| s.is_none()));
    // The wrist is not watched: nothing of it, even a stray frame.
    operator.receive_frame("wrist_view", 2, 2, vec![7; 12], &stamped(9));
    settle().await;
    let got = received.lock().unwrap().clone();
    assert!(got
        .iter()
        .all(|(track, _)| track == "scene" || track == "main_video"));
    assert_eq!(got.len(), arrived.len() + other_output);

    operator.disconnect().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_view_that_is_no_longer_watched_delivers_nothing_and_the_new_one_its_stamps() {
    let (operator, connection, received) = joined().await;
    let mut model = Model::default();

    operator.watch(["scene"]).await.unwrap();
    for n in 0..4 {
        model.emit(&connection, "scene", stamp(1_000_000, n));
    }
    model.arrive(&operator, 4);
    assert_eq!(wait_for(&received, 4).await.len(), 4);

    // Swapping the scene for the wrist: frames of the scene's view still on
    // their way are dropped.
    operator.watch(["wrist"]).await.unwrap();
    operator.receive_frame("scene_view", 2, 2, vec![7; 12], &stamped(9));
    for n in 0..3 {
        model.emit(&connection, "scene", stamp(1_000_000, 4 + n));
        model.emit(&connection, "wrist", stamp(2_000_000, n));
    }
    let wrist = model.arrive(&operator, 3);

    let got = wait_for(&received, 7).await;
    assert_eq!(
        got[4..],
        wrist
            .iter()
            .map(|s| ("wrist".to_string(), Some(*s)))
            .collect::<Vec<_>>()
    );
    settle().await;
    assert_eq!(received.lock().unwrap().len(), 7);

    operator.disconnect().await;
}

/// The tracks of frames that reached the callback, in order.
fn tracks_received(received: &Received) -> Vec<String> {
    received
        .lock()
        .unwrap()
        .iter()
        .map(|(track, _)| track.clone())
        .collect()
}

#[tokio::test(flavor = "multi_thread")]
async fn a_pause_that_fails_keeps_delivering_the_output_still_watched() {
    let (operator, connection, received) = joined().await;
    operator.watch(["main_video"]).await.unwrap();
    connection
        .fail_pause
        .lock()
        .unwrap()
        .push("main_video".into());

    // Pausing main_video fails first, so nothing else is resumed.
    assert!(operator.watch(["scene"]).await.is_err());
    assert_eq!(operator.watched().await, ["main_video"]);

    // What watched() lists is what is delivered: main_video, not the view.
    operator.receive_frame("main_video", 2, 2, vec![7; 12], &[]);
    operator.receive_frame("scene_view", 2, 2, vec![7; 12], &stamped(9));
    wait_for(&received, 1).await;
    settle().await;
    assert_eq!(tracks_received(&received), ["main_video"]);

    operator.disconnect().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_resume_that_fails_delivers_nothing_of_the_output_it_could_not_resume() {
    let (operator, connection, received) = joined().await;
    operator.watch(["scene"]).await.unwrap();
    connection
        .fail_resume
        .lock()
        .unwrap()
        .push("main_video".into());

    // scene_view stays resumed; main_video is refused.
    assert!(operator.watch(["main_video", "scene"]).await.is_err());
    assert_eq!(operator.watched().await, ["scene_view"]);

    // What watched() lists is what is delivered: the view that stayed
    // resumed, and nothing of main_video, which was asked for but never
    // resumed.
    operator.receive_frame("main_video", 2, 2, vec![7; 12], &[]);
    operator.receive_frame("scene_view", 2, 2, vec![7; 12], &stamped(9));
    wait_for(&received, 1).await;
    settle().await;
    assert_eq!(tracks_received(&received), ["scene"]);

    operator.disconnect().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn an_operator_joins_a_stepped_session_and_watches_a_view_with_its_stamps() {
    watches_a_stepped_session_over(true).await;
}

/// An operator sends no step and receives no step result, only the
/// broadcast actions, so it observes a stepped session over a data channel
/// that did not negotiate chunking.
#[tokio::test(flavor = "multi_thread")]
async fn an_operator_watches_a_stepped_session_over_an_unchunked_data_channel() {
    watches_a_stepped_session_over(false).await;
}

async fn watches_a_stepped_session_over(chunked: bool) {
    let (operator, connection, received) = joined_over(Some("stepped"), chunked).await;
    let mut model = Model::default();
    operator.watch(["scene"]).await.unwrap();

    for n in 0..3 {
        model.emit(&connection, "scene", stamp(1_000_000, n));
    }
    model.arrive(&operator, 3);
    connection.broadcast(model.actions(0, stamp(1_000_000, 2)));

    let got = wait_for(&received, 3).await;
    let stamps: Vec<Option<i64>> = got.iter().map(|(_, s)| *s).collect();
    assert_eq!(
        stamps,
        (0..3)
            .map(|n| Some(stamp(1_000_000, n)))
            .collect::<Vec<_>>()
    );
    operator.disconnect().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn an_operator_refuses_a_session_in_a_mode_it_does_not_know() {
    let (tx, _rx) = mpsc::unbounded();
    let connection = Arc::new(Connection {
        events: tx,
        sending: Mutex::default(),
        fail_resume: Mutex::default(),
        fail_pause: Mutex::default(),
        chunked: true,
    });
    let deps = ReactorDeps {
        http: Arc::new(Runtime {
            generation: Some("batched"),
        }) as SharedHttp,
        auth: Arc::new(StaticAuth(None)) as SharedAuth,
        platform: Arc::new(TokioPlatform) as SharedPlatform,
        peer: connection as SharedPeer,
    };
    let operator = Operator::new(deps, OperatorConfig::new(API_URL, SESSION).with_local(true));
    let result = tokio::time::timeout(Duration::from_secs(5), operator.connect())
        .await
        .expect("connect() must not hang");
    assert!(
        matches!(
            result,
            Err(reactor_robot::OperatorError::Core(
                CoreError::UnsupportedSessionGeneration { .. }
            ))
        ),
        "{result:?}"
    );
    let Err(reactor_robot::OperatorError::Core(error)) = result else {
        unreachable!()
    };
    assert_eq!(
        error.code(),
        reactor_core::error::codes::GENERATION_MODE_MISMATCH
    );
    let message = error.to_string();
    assert!(message.contains("batched"), "{message}");
    assert!(
        !message.contains("streamed"),
        "the operator requested no mode: {message}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_frame_keeps_its_own_stamp_whatever_frames_were_lost_before_it() {
    let (operator, connection, received) = joined().await;
    let mut model = Model::default();
    operator.watch(["scene"]).await.unwrap();

    for n in 0..6 {
        model.emit(&connection, "scene", stamp(1_000_000, n));
    }
    let mut arrived = model.arrive(&operator, 2);
    model.lose(2);
    arrived.extend(model.arrive(&operator, 2));

    let got = wait_for(&received, 4).await;
    assert_eq!(
        got,
        arrived
            .iter()
            .map(|s| ("scene".to_string(), Some(*s)))
            .collect::<Vec<_>>()
    );
    assert_eq!(
        arrived,
        [
            stamp(1_000_000, 0),
            stamp(1_000_000, 1),
            stamp(1_000_000, 4),
            stamp(1_000_000, 5)
        ]
    );

    operator.disconnect().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_view_frame_with_no_stamp_in_its_metadata_arrives_without_one() {
    let (operator, _connection, received) = joined().await;
    operator.watch(["scene"]).await.unwrap();

    for metadata in [
        &b""[..],
        b"not json",
        br#"{"capture_time_us": "soon"}"#,
        br#"{"seq": 3}"#,
    ] {
        operator.receive_frame("scene_view", 2, 2, vec![7; 12], metadata);
    }
    operator.receive_frame("scene_view", 2, 2, vec![7; 12], &stamped(5_000));

    let got = wait_for(&received, 5).await;
    let stamps: Vec<Option<i64>> = got.iter().map(|(_, stamp)| *stamp).collect();
    assert_eq!(stamps, [None, None, None, None, Some(5_000)]);

    operator.disconnect().await;
}
