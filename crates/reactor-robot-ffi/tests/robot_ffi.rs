//! The robot's C ABI, called as a host calls it, against a runtime played
//! in-process.
//!
//! [`LocalRuntime`] answers the local HTTP API and the WebRTC signaling, and
//! [`PolicyTransport`] stands in for the peer connection, answering the
//! control channel as the runtime does and sending the model's messages on
//! the data channel. The robot under test is connected through
//! `connect_with_deps`, the core of `reactor_robot_connect` with the
//! transport left to the caller; everything after that goes through the C
//! entry points.

#[path = "support/robot_runtime.rs"]
mod robot_runtime;

use robot_runtime::*;

/// What the C callback copied out of each call.
#[derive(Default)]
struct Seen {
    actions: Mutex<Vec<Value>>,
    /// Set while a call is inside the callback.
    inside: AtomicBool,
    /// Set by the test to let a blocked call return.
    release: AtomicBool,
    /// Whether calls block until `release`.
    block: AtomicBool,
    calls: AtomicUsize,
}

unsafe extern "C" fn record(actions: *const ReactorRobotActions, user_data: *mut c_void) {
    let seen = &*(user_data as *const Seen);
    let a = &*actions;
    let chunk = std::slice::from_raw_parts(a.chunk, a.rows * a.columns).to_vec();
    let names: Option<Vec<String>> = (!a.names.is_null()).then(|| {
        std::slice::from_raw_parts(a.names, a.columns)
            .iter()
            .map(|n| CStr::from_ptr(*n).to_str().unwrap().to_owned())
            .collect()
    });
    let extra: Value =
        serde_json::from_str(CStr::from_ptr(a.extra_json).to_str().unwrap()).unwrap();
    seen.actions.lock().unwrap().push(json!({
        "step": a.step,
        "capture_time_us": a.capture_time_us,
        "rows": a.rows,
        "columns": a.columns,
        "chunk": chunk,
        "dt_ms": a.dt_ms,
        "names": names,
        "extra": extra,
        "generate_ms": a.generate_ms,
        "observation_age_ms": a.observation_age_ms,
        "episode_id": a.episode_id,
        "capture_to_action_ms": (a.has_capture_to_action_ms != 0).then_some(a.capture_to_action_ms),
    }));
    seen.inside.store(true, Ordering::SeqCst);
    while seen.block.load(Ordering::SeqCst) && !seen.release.load(Ordering::SeqCst) {
        thread::sleep(Duration::from_millis(1));
    }
    seen.calls.fetch_add(1, Ordering::SeqCst);
    seen.inside.store(false, Ordering::SeqCst);
}

#[test]
fn the_actions_reach_the_c_callback_with_every_field_and_the_user_data() {
    let (robot, transport) = connected();
    let seen = Box::new(Seen::default());
    let user_data = &*seen as *const Seen as *mut c_void;
    unsafe {
        assert_eq!(
            reactor_robot_on_actions(robot, Some(record), user_data),
            REACTOR_ROBOT_OK
        );
    }
    transport.broadcast(actions(0));
    transport.broadcast(actions(1));
    wait_for("two actions", || seen.calls.load(Ordering::SeqCst) == 2);

    let got = seen.actions.lock().unwrap().clone();
    assert_eq!(got[0]["step"], 0);
    assert_eq!(got[1]["step"], 1);
    assert_eq!(got[1]["capture_time_us"], 1_033_000);
    assert_eq!(
        (got[1]["rows"].clone(), got[1]["columns"].clone()),
        (json!(2), json!(2))
    );
    assert_eq!(got[1]["chunk"], json!([1.0, 0.5, 1.25, 0.75]));
    assert_eq!(got[1]["dt_ms"], 20.0);
    assert_eq!(got[1]["names"], json!(["j0", "j1"]));
    assert_eq!(got[1]["extra"], json!({"gripper": "open"}));
    assert_eq!(got[1]["generate_ms"], 4.0);
    assert_eq!(got[1]["observation_age_ms"], 6.0);
    // A model without episodes names none: 0.
    assert_eq!(got[1]["episode_id"], 0);
    // Not sent: absent, as from a runtime that does not send it.
    assert_eq!(got[1]["capture_to_action_ms"], Value::Null);

    // Unnamed columns arrive as a null pointer.
    let mut unnamed = actions(2);
    unnamed["data"]["names"] = Value::Null;
    transport.broadcast(unnamed);
    wait_for("the unnamed actions", || {
        seen.calls.load(Ordering::SeqCst) == 3
    });
    assert_eq!(seen.actions.lock().unwrap()[2]["names"], Value::Null);

    // The latency, once the runtime sends it, is carried with its flag set.
    let mut timed = actions(3);
    timed["data"]["capture_to_action_ms"] = json!(47.5);
    transport.broadcast(timed);
    wait_for("the timed actions", || {
        seen.calls.load(Ordering::SeqCst) == 4
    });
    assert_eq!(
        seen.actions.lock().unwrap()[3]["capture_to_action_ms"],
        json!(47.5)
    );

    unsafe { assert_eq!(reactor_robot_destroy(robot), 0) };
}

#[test]
fn episodes_start_and_end_through_the_c_abi_and_a_chunk_of_another_is_dropped() {
    let (robot, transport) = connected();
    let seen = Box::new(Seen::default());
    let user_data = &*seen as *const Seen as *mut c_void;
    let start =
        CString::new(r#"{"task": "pick the cube", "seed": 7, "metadata": {"k": 1}}"#).unwrap();
    unsafe {
        assert_eq!(
            reactor_robot_on_actions(robot, Some(record), user_data),
            REACTOR_ROBOT_OK
        );
        let mut episode = 0_u64;
        let mut error: *mut c_char = ptr::null_mut();
        assert_eq!(
            reactor_robot_start_episode(robot, start.as_ptr(), &mut episode, &mut error),
            REACTOR_ROBOT_OK
        );
        assert_eq!(episode, 1);
        assert!(error.is_null());

        let with_episode = |step: u64, id: u64| {
            let mut message = actions(step);
            message["data"]["episode_id"] = json!(id);
            transport.broadcast(message);
        };
        with_episode(0, 1);
        wait_for("the episode's step", || {
            seen.calls.load(Ordering::SeqCst) == 1
        });

        let mut ended = -1;
        assert_eq!(
            reactor_robot_end_episode(robot, 1, 1, &mut ended, &mut error),
            REACTOR_ROBOT_OK
        );
        assert_eq!(ended, 1);
        // Ending it again sends nothing: it no longer runs.
        assert_eq!(
            reactor_robot_end_episode(robot, 1, 0, &mut ended, &mut error),
            REACTOR_ROBOT_OK
        );
        assert_eq!(ended, 0);

        // Null asks nothing of the episode.
        assert_eq!(
            reactor_robot_start_episode(robot, ptr::null(), &mut episode, &mut error),
            REACTOR_ROBOT_OK
        );
        assert_eq!(episode, 2);
        with_episode(1, 1);
        with_episode(2, 2);
        wait_for("the second episode's step", || {
            seen.calls.load(Ordering::SeqCst) == 2
        });
        let got = seen.actions.lock().unwrap().clone();
        assert_eq!(
            got.iter()
                .map(|a| (a["step"].clone(), a["episode_id"].clone()))
                .collect::<Vec<_>>(),
            [(json!(0), json!(1)), (json!(2), json!(2))]
        );

        let sent: Vec<Value> = transport.sent.lock().unwrap().clone();
        assert_eq!(
            sent,
            [
                json!({"type": "start_episode", "data":
                    {"task": "pick the cube", "seed": 7.0, "metadata": {"k": 1.0}}}),
                json!({"type": "end_episode", "data": {"result": "aborted", "episode_id": 1.0}}),
                json!({"type": "start_episode", "data": {}}),
            ]
        );

        // An unknown key, or a field of the wrong type, is refused before
        // anything is sent.
        for bad in [r#"{"task": "x", "speed": 2}"#, r#"{"seed": "7"}"#, "[]"] {
            let bad = CString::new(bad).unwrap();
            episode = 99;
            assert_eq!(
                reactor_robot_start_episode(robot, bad.as_ptr(), &mut episode, &mut error),
                REACTOR_ROBOT_INVALID_ARGUMENT
            );
            assert!(!take_message(error).is_empty());
            error = ptr::null_mut();
            assert_eq!(episode, 99);
        }
        assert_eq!(transport.sent.lock().unwrap().len(), 3);
        assert_eq!(
            reactor_robot_start_episode(
                ptr::null_mut(),
                ptr::null(),
                &mut episode,
                ptr::null_mut()
            ),
            REACTOR_ROBOT_INVALID_ARGUMENT
        );
        assert_eq!(
            reactor_robot_end_episode(robot, 2, 0, ptr::null_mut(), ptr::null_mut()),
            REACTOR_ROBOT_INVALID_ARGUMENT
        );

        // An end that says something the model does not know, or names an
        // episode of its own, is refused before anything is sent.
        let mut end_with = |end: *const c_char, ended: &mut c_int| {
            reactor_robot_end_episode_with(robot, 2, end, ended, &mut error)
        };
        ended = -1;
        for bad in [r#"{"result": "won"}"#, r#"{"episode_id": 2}"#, "[]"] {
            let bad = CString::new(bad).unwrap();
            assert_eq!(
                end_with(bad.as_ptr(), &mut ended),
                REACTOR_ROBOT_INVALID_ARGUMENT
            );
        }
        assert_eq!(ended, -1);
        assert_eq!(transport.sent.lock().unwrap().len(), 3);
        let won = CString::new(r#"{"result": "success", "detail": "in the bin"}"#).unwrap();
        assert_eq!(end_with(won.as_ptr(), &mut ended), REACTOR_ROBOT_OK);
        assert_eq!(ended, 1);
        assert_eq!(
            transport.sent.lock().unwrap().last().unwrap(),
            &json!({"type": "end_episode", "data":
                {"result": "success", "detail": "in the bin", "episode_id": 2.0}})
        );
        // Null declares nothing; the episode no longer runs, so nothing is sent.
        assert_eq!(end_with(ptr::null(), &mut ended), REACTOR_ROBOT_OK);
        assert_eq!(ended, 0);
        assert_eq!(transport.sent.lock().unwrap().len(), 4);
        assert_eq!(reactor_robot_destroy(robot), 0);
    }
}

/// Waits on `run` on a thread of its own, as a host does while it keeps
/// sending, and returns the status and the result or error message.
fn wait_on(run: *mut ReactorEpisodeRun) -> thread::JoinHandle<(c_int, String)> {
    let run = run as usize;
    thread::spawn(move || unsafe {
        let run = run as *mut ReactorEpisodeRun;
        let (mut result, mut error): (*mut c_char, *mut c_char) =
            (ptr::null_mut(), ptr::null_mut());
        let status = reactor_episode_run_wait(run, &mut result, &mut error);
        reactor_episode_run_free(run);
        let text = if status == REACTOR_ROBOT_OK {
            take_message(result)
        } else {
            take_message(error)
        };
        (status, text)
    })
}

#[test]
fn an_episode_runs_through_the_c_abi_until_its_max_steps() {
    let (robot, transport) = connected();
    let seen = Box::new(Seen::default());
    let user_data = &*seen as *const Seen as *mut c_void;
    unsafe {
        assert_eq!(
            reactor_robot_on_actions(robot, Some(record), user_data),
            REACTOR_ROBOT_OK
        );
        let mut episode = 0_u64;
        let mut error: *mut c_char = ptr::null_mut();
        assert_eq!(
            reactor_robot_start_episode(robot, ptr::null(), &mut episode, &mut error),
            REACTOR_ROBOT_OK
        );
        let waiting = wait_on(reactor_robot_episode_run(robot, episode, 2));
        for step in 0..2 {
            let mut message = actions(step);
            message["data"]["episode_id"] = json!(episode);
            transport.broadcast(message);
        }
        let (status, result) = waiting.join().unwrap();
        assert_eq!(status, REACTOR_ROBOT_OK, "{result}");
        let result: Value = serde_json::from_str(&result).unwrap();
        assert_eq!(result["episode_id"], json!(episode));
        assert_eq!(result["result"], json!("success"));
        assert_eq!(result["reached_max_steps"], json!(true));
        assert!(result["steps"].is_u64() && result["duration_ms"].is_f64());
        assert_eq!(seen.calls.load(Ordering::SeqCst), 2);
        assert_eq!(
            transport.sent.lock().unwrap().last().unwrap(),
            &json!({"type": "end_episode", "data": {"episode_id": episode as f64}})
        );

        // An episode that is not the newest to run or end is refused.
        let waiting = wait_on(reactor_robot_episode_run(robot, 9, -1));
        assert_eq!(waiting.join().unwrap().0, REACTOR_ROBOT_INVALID_ARGUMENT);

        assert!(reactor_robot_episode_run(ptr::null_mut(), 1, -1).is_null());
        let mut result: *mut c_char = ptr::null_mut();
        assert_eq!(
            reactor_episode_run_wait(ptr::null_mut(), &mut result, ptr::null_mut()),
            REACTOR_ROBOT_INVALID_ARGUMENT
        );
        reactor_episode_run_free(ptr::null_mut());
        assert_eq!(reactor_robot_destroy(robot), 0);
    }
}

#[test]
fn destroy_ends_the_wait_on_a_running_episode() {
    let (robot, _transport) = connected();
    unsafe {
        let mut episode = 0_u64;
        let mut error: *mut c_char = ptr::null_mut();
        assert_eq!(
            reactor_robot_start_episode(robot, ptr::null(), &mut episode, &mut error),
            REACTOR_ROBOT_OK
        );
        let waiting = wait_on(reactor_robot_episode_run(robot, episode, -1));
        thread::sleep(Duration::from_millis(20));
        assert!(!waiting.is_finished());
        assert_eq!(reactor_robot_destroy(robot), 0);
        let (status, message) = waiting.join().unwrap();
        assert_eq!(status, REACTOR_ROBOT_NOT_CONNECTED, "{message}");
    }
}

#[test]
fn destroy_waits_for_the_callback_in_flight_and_none_runs_after() {
    let (robot, transport) = connected();
    let seen = Arc::new(Seen::default());
    seen.block.store(true, Ordering::SeqCst);
    unsafe {
        reactor_robot_on_actions(robot, Some(record), Arc::as_ptr(&seen) as *mut c_void);
    }
    transport.broadcast(actions(0));
    wait_for("the callback to be entered", || {
        seen.inside.load(Ordering::SeqCst)
    });

    let robot_addr = robot as usize;
    let returned = Arc::new(AtomicBool::new(false));
    let flag = returned.clone();
    let destroyer = thread::spawn(move || {
        let status = unsafe { reactor_robot_destroy(robot_addr as *mut ReactorRobot) };
        flag.store(true, Ordering::SeqCst);
        status
    });
    // More actions while destroy is waiting: none of them may start a call.
    transport.broadcast(actions(1));
    thread::sleep(Duration::from_millis(200));
    assert!(
        !returned.load(Ordering::SeqCst),
        "destroy returned while a callback was still running"
    );

    seen.release.store(true, Ordering::SeqCst);
    assert_eq!(destroyer.join().unwrap(), 0);
    assert!(!seen.inside.load(Ordering::SeqCst));
    let calls = seen.calls.load(Ordering::SeqCst);
    assert_eq!(calls, 1);

    // After a 0, nothing calls back, whatever the transport still delivers.
    transport.broadcast(actions(2));
    thread::sleep(Duration::from_millis(100));
    assert_eq!(seen.calls.load(Ordering::SeqCst), calls);
}

/// The robot a callback destroys from inside itself, and what destroy said.
struct Reentrant {
    robot: AtomicUsize,
    status: Mutex<Option<c_int>>,
}

unsafe extern "C" fn destroy_from_inside(_: *const ReactorRobotActions, user_data: *mut c_void) {
    let reentrant = &*(user_data as *const Reentrant);
    let robot = reentrant.robot.swap(0, Ordering::SeqCst);
    if robot != 0 {
        let status = reactor_robot_destroy(robot as *mut ReactorRobot);
        *reentrant.status.lock().unwrap() = Some(status);
    }
}

#[test]
fn destroy_from_inside_the_callback_returns_minus_one_without_waiting_on_itself() {
    let (robot, transport) = connected();
    let reentrant = Arc::new(Reentrant {
        robot: AtomicUsize::new(robot as usize),
        status: Mutex::default(),
    });
    unsafe {
        reactor_robot_on_actions(
            robot,
            Some(destroy_from_inside),
            Arc::as_ptr(&reentrant) as *mut c_void,
        );
    }
    transport.broadcast(actions(0));
    wait_for("destroy to return", || {
        reentrant.status.lock().unwrap().is_some()
    });
    assert_eq!(*reentrant.status.lock().unwrap(), Some(-1));
}

#[test]
fn a_capture_sends_its_state_under_its_stamp() {
    let (robot, transport) = connected();
    unsafe {
        let before = reactor_robot_clock_now_us();
        let capture = reactor_robot_capture_begin(robot);
        assert!(!capture.is_null());
        let stamp = reactor_capture_time_us(capture);
        assert!(before <= stamp && stamp <= reactor_robot_clock_now_us());

        let scene = CString::new("scene").unwrap();
        let mut pixels = [7u8; 4 * 2 * 3];
        let mut error = ptr::null_mut();
        let status = reactor_capture_frame(
            capture,
            scene.as_ptr(),
            REACTOR_PIXEL_FORMAT_RGB8,
            4,
            2,
            pixels.as_ptr(),
            pixels.len(),
            ptr::null(),
            &mut error,
        );
        assert_eq!(status, REACTOR_ROBOT_OK);
        assert!(error.is_null());
        // The capture copied the frame; the buffer is the caller's again.
        pixels.fill(0);

        let state = CString::new(r#"{"joints": [0.1, 0.2]}"#).unwrap();
        assert_eq!(
            reactor_capture_state_json(capture, state.as_ptr(), &mut error),
            REACTOR_ROBOT_OK
        );
        assert_eq!(
            reactor_robot_send(robot, capture, &mut error),
            REACTOR_ROBOT_OK
        );

        wait_for("the observe message", || {
            transport
                .sent
                .lock()
                .unwrap()
                .iter()
                .any(|m| m["type"] == "observe")
        });
        let observe = transport
            .sent
            .lock()
            .unwrap()
            .iter()
            .find(|m| m["type"] == "observe")
            .cloned()
            .unwrap();
        assert_eq!(
            observe["data"]["capture_time_us"].as_f64(),
            Some(stamp as f64)
        );
        assert_eq!(observe["data"]["state"], json!({"joints": [0.1, 0.2]}));

        // A frame with no stamp of its own carries the capture's; one stamped
        // in hardware carries that stamp, to the encoder.
        let second = reactor_robot_capture_begin(robot);
        let hardware: i64 = reactor_capture_time_us(second) + 1_500;
        let status = reactor_capture_frame(
            second,
            scene.as_ptr(),
            REACTOR_PIXEL_FORMAT_RGB8,
            4,
            2,
            pixels.as_ptr(),
            pixels.len(),
            &hardware,
            &mut error,
        );
        assert_eq!(status, REACTOR_ROBOT_OK);
        assert_eq!(
            reactor_robot_send(robot, second, &mut error),
            REACTOR_ROBOT_OK
        );
        wait_for("both frames at the encoder", || {
            transport.frames.lock().unwrap().len() == 2
        });
        assert_eq!(
            *transport.frames.lock().unwrap(),
            [
                ("scene".to_string(), stamp),
                ("scene".to_string(), hardware)
            ]
        );

        assert_eq!(reactor_robot_destroy(robot), 0);
    }
}

#[test]
fn a_stepped_robot_sends_each_capture_as_a_step_and_its_result_reaches_the_c_callback() {
    let (robot, transport) = connect(
        RobotConfig::new(API_URL, "robot-echo")
            .with_local(true)
            .with_mode(Mode::Stepped),
    );
    let robot = robot.expect("the stepped robot connects");
    let seen = Box::new(Seen::default());
    let user_data = &*seen as *const Seen as *mut c_void;
    let scene = CString::new("scene").unwrap();
    let pixels = [7u8; 4 * 2 * 3];
    let mut stamps = Vec::new();
    unsafe {
        assert_eq!(
            reactor_robot_on_actions(robot, Some(record), user_data),
            REACTOR_ROBOT_OK
        );
        for joints in [0.1, 0.2] {
            let capture = reactor_robot_capture_begin(robot);
            assert!(!capture.is_null());
            stamps.push(reactor_capture_time_us(capture));
            let mut error = ptr::null_mut();
            assert_eq!(
                reactor_capture_frame(
                    capture,
                    scene.as_ptr(),
                    REACTOR_PIXEL_FORMAT_RGB8,
                    4,
                    2,
                    pixels.as_ptr(),
                    pixels.len(),
                    ptr::null(),
                    &mut error,
                ),
                REACTOR_ROBOT_OK
            );
            let state = CString::new(json!({ "joints": [joints] }).to_string()).unwrap();
            assert_eq!(
                reactor_capture_state_json(capture, state.as_ptr(), &mut error),
                REACTOR_ROBOT_OK
            );
            assert_eq!(
                reactor_robot_send(robot, capture, &mut error),
                REACTOR_ROBOT_OK
            );
            let sent = stamps.len();
            // One step at a time: the next capture goes once this one's
            // result came back.
            wait_for("the step's actions", || {
                seen.calls.load(Ordering::SeqCst) == sent
            });
        }
    }

    // Each capture was one step request, its state in the step's observe
    // call under its stamp, and never an observe message of its own.
    let steps = transport.steps.lock().unwrap().clone();
    assert_eq!(steps.len(), 2);
    for (commands, (stamp, joints)) in steps.iter().zip(stamps.iter().zip([0.1, 0.2])) {
        assert_eq!(
            commands,
            &vec![json!({"type": "observe", "data": {
                "capture_time_us": *stamp as f64,
                "state": {"joints": [joints]},
            }})]
        );
    }
    assert!(!transport
        .sent
        .lock()
        .unwrap()
        .iter()
        .any(|m| m["type"] == "observe"));
    let got = seen.actions.lock().unwrap().clone();
    let got_stamps: Vec<_> = got.iter().map(|a| a["capture_time_us"].clone()).collect();
    assert_eq!(got_stamps, vec![json!(stamps[0]), json!(stamps[1])]);
    assert_eq!(got[1]["step"], 1);
    assert_eq!(got[1]["chunk"], json!([1.0, 0.5, 1.25, 0.75]));

    unsafe { assert_eq!(reactor_robot_destroy(robot), 0) };
}

#[test]
fn a_step_that_worked_without_actions_is_told_apart_from_one_that_failed() {
    let (robot, _transport) = connect(
        RobotConfig::new(API_URL, "robot-echo")
            .with_local(true)
            .with_mode(Mode::Stepped),
    );
    let robot = robot.expect("the stepped robot connects");
    let outcomes: &'static Mutex<Vec<Outcome>> = Box::leak(Box::default());
    unsafe {
        for (state, outcome) in [
            (json!({"no_actions": true}), REACTOR_PENDING_NO_ACTIONS),
            (json!({"fail": true}), REACTOR_PENDING_FAILED),
            (json!({"joints": [0.1]}), REACTOR_PENDING_ACTIONS),
        ] {
            let capture = reactor_robot_capture_begin(robot);
            let stamp = reactor_capture_time_us(capture);
            let state = CString::new(state.to_string()).unwrap();
            let mut error = ptr::null_mut();
            assert_eq!(
                reactor_capture_state_json(capture, state.as_ptr(), &mut error),
                REACTOR_ROBOT_OK
            );
            let user_data = outcomes as *const _ as *mut c_void;
            assert_eq!(
                reactor_robot_send_pending(
                    robot,
                    capture,
                    Some(record_outcome),
                    user_data,
                    &mut error
                ),
                REACTOR_ROBOT_OK
            );
            let got = outcome_of(outcomes, stamp);
            assert_eq!(got.outcome, outcome, "{}", got.message);
            let answered = outcome == REACTOR_PENDING_ACTIONS;
            assert_eq!(got.actions_capture_time_us, answered.then_some(stamp));
            assert_eq!(got.message.is_empty(), answered, "{}", got.message);
        }
        assert_eq!(reactor_robot_destroy(robot), 0);
    }
}

#[test]
fn an_episodes_step_results_are_read_and_recorded_through_the_c_abi() {
    let (robot, _transport) = connected();
    let dir = std::env::temp_dir().join(format!("reactor-ffi-record-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    unsafe {
        let mut json: *mut c_char = ptr::null_mut();
        let mut error: *mut c_char = ptr::null_mut();
        assert_eq!(
            reactor_robot_episode_steps(robot, 1, &mut json, &mut error),
            REACTOR_ROBOT_OK
        );
        let steps: Value = serde_json::from_str(CStr::from_ptr(json).to_str().unwrap()).unwrap();
        reactor_robot_free_string(json);
        assert_eq!(steps.as_array().unwrap().len(), 1);
        assert_eq!(steps[0]["chunk"], json!([[0.5]]));
        assert_eq!(steps[0]["files"][0]["name"], "step.json");

        let path = CString::new(dir.to_str().unwrap()).unwrap();
        json = ptr::null_mut();
        assert_eq!(
            reactor_robot_episode_record(robot, 1, path.as_ptr(), &mut json, &mut error),
            REACTOR_ROBOT_OK
        );
        let recording: Value =
            serde_json::from_str(CStr::from_ptr(json).to_str().unwrap()).unwrap();
        reactor_robot_free_string(json);
        // The id the robot minted for its local session, not the transport's.
        let session_id = recording["session_id"].as_str().unwrap();
        assert_ne!(session_id, "sess_1");
        assert_eq!(session_id.len(), 36, "{session_id}");
        assert_eq!(recording["cameras"], json!(["scene"]));
        assert_eq!(recording["steps"], json!([1]));
        assert_eq!(recording["episode"]["result"], "success");
        assert!(dir.join("steps/00000001/step.json").is_file());

        // Into a directory that holds anything, nothing is written.
        assert_eq!(
            reactor_robot_episode_record(robot, 1, path.as_ptr(), &mut json, &mut error),
            REACTOR_ROBOT_INVALID_ARGUMENT
        );
        assert!(take_message(error).contains("not empty"));
        // An episode with no step left.
        error = ptr::null_mut();
        json = ptr::null_mut();
        assert_eq!(
            reactor_robot_episode_steps(robot, 2, &mut json, &mut error),
            REACTOR_ROBOT_OK
        );
        assert_eq!(CStr::from_ptr(json).to_str().unwrap(), "[]");
        reactor_robot_free_string(json);
        assert_eq!(
            reactor_robot_episode_steps(ptr::null_mut(), 1, &mut json, ptr::null_mut()),
            REACTOR_ROBOT_INVALID_ARGUMENT
        );
        assert_eq!(
            reactor_robot_episode_record(robot, 1, ptr::null(), &mut json, ptr::null_mut()),
            REACTOR_ROBOT_INVALID_ARGUMENT
        );
        reactor_robot_destroy(robot);
    }
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn refused_arguments_return_a_status_and_a_message() {
    let (robot, _transport) = connected();
    unsafe {
        let scene = CString::new("scene").unwrap();
        let pixels = [0u8; 4 * 2 * 3];
        let capture = reactor_robot_capture_begin(robot);
        let mut error = ptr::null_mut();

        // A buffer of the wrong size.
        let status = reactor_capture_frame(
            capture,
            scene.as_ptr(),
            REACTOR_PIXEL_FORMAT_RGB8,
            4,
            3,
            pixels.as_ptr(),
            pixels.len(),
            ptr::null(),
            &mut error,
        );
        assert_eq!(status, REACTOR_ROBOT_INVALID_ARGUMENT);
        assert!(take_message(error).contains("24 bytes"));

        // An unknown pixel format.
        error = ptr::null_mut();
        let status = reactor_capture_frame(
            capture,
            scene.as_ptr(),
            99,
            4,
            2,
            pixels.as_ptr(),
            pixels.len(),
            ptr::null(),
            &mut error,
        );
        assert_eq!(status, REACTOR_ROBOT_INVALID_ARGUMENT);
        assert!(take_message(error).contains("pixel format"));

        // A negative hardware stamp.
        error = ptr::null_mut();
        let negative = -5i64;
        let status = reactor_capture_frame(
            capture,
            scene.as_ptr(),
            REACTOR_PIXEL_FORMAT_RGB8,
            4,
            2,
            pixels.as_ptr(),
            pixels.len(),
            &negative,
            &mut error,
        );
        assert_eq!(status, REACTOR_ROBOT_INVALID_ARGUMENT);
        assert!(take_message(error).contains("negative"));

        // A state that is not JSON, and one that is not an object.
        for (raw, expected) in [("{nope", "not JSON"), ("[1, 2]", "array")] {
            error = ptr::null_mut();
            let state = CString::new(raw).unwrap();
            let status = reactor_capture_state_json(capture, state.as_ptr(), &mut error);
            assert_eq!(status, REACTOR_ROBOT_INVALID_ARGUMENT);
            assert!(take_message(error).contains(expected), "{raw}");
        }

        // Null pointers. A null error_out only loses the message.
        error = ptr::null_mut();
        let status = reactor_capture_state_json(ptr::null_mut(), scene.as_ptr(), &mut error);
        assert_eq!(status, REACTOR_ROBOT_INVALID_ARGUMENT);
        assert!(take_message(error).contains("capture is null"));
        assert_eq!(
            reactor_capture_state_json(capture, ptr::null(), ptr::null_mut()),
            REACTOR_ROBOT_INVALID_ARGUMENT
        );
        error = ptr::null_mut();
        assert_eq!(
            reactor_robot_send(robot, ptr::null_mut(), &mut error),
            REACTOR_ROBOT_INVALID_ARGUMENT
        );
        assert!(take_message(error).contains("capture is null"));
        assert_eq!(
            reactor_robot_on_actions(ptr::null_mut(), None, ptr::null_mut()),
            REACTOR_ROBOT_INVALID_ARGUMENT
        );
        assert!(reactor_robot_capture_begin(ptr::null_mut()).is_null());
        assert_eq!(reactor_capture_time_us(ptr::null()), -1);
        reactor_capture_free(ptr::null_mut());
        assert_eq!(reactor_robot_destroy(ptr::null_mut()), 0);

        // A frame of a camera the robot did not publish: nothing is sent, and
        // the capture is consumed all the same.
        let wrist = CString::new("wrist").unwrap();
        assert_eq!(
            reactor_capture_frame(
                capture,
                wrist.as_ptr(),
                REACTOR_PIXEL_FORMAT_RGB8,
                4,
                2,
                pixels.as_ptr(),
                pixels.len(),
                ptr::null(),
                ptr::null_mut(),
            ),
            REACTOR_ROBOT_OK
        );
        error = ptr::null_mut();
        assert_eq!(
            reactor_robot_send(robot, capture, &mut error),
            REACTOR_ROBOT_UNKNOWN_CAMERA
        );
        assert!(take_message(error).contains("wrist"));

        // A capture that is never sent is freed.
        reactor_capture_free(reactor_robot_capture_begin(robot));

        assert_eq!(reactor_robot_destroy(robot), 0);
    }
}

#[test]
fn the_session_id_and_the_media_received_are_read_through_the_c_abi() {
    let (tx, rx) = mpsc::unbounded();
    let transport = Arc::new(PolicyTransport {
        events: tx,
        sent: Mutex::default(),
        frames: Mutex::default(),
        episodes: Mutex::default(),
        hold_set: AtomicBool::new(false),
        held_set: Mutex::default(),
        joins: AtomicUsize::new(0),
        steps: Mutex::default(),
    });
    let deps = ReactorDeps {
        http: Arc::new(LocalRuntime::default()) as SharedHttp,
        auth: Arc::new(StaticAuth(None)) as SharedAuth,
        platform: Arc::new(TokioPlatform::new()) as SharedPlatform,
        peer: transport.clone() as SharedPeer,
    };
    let media = Arc::new(MediaReceived::default());
    let config = RobotConfig::new(API_URL, "robot-echo").with_local(true);
    let robot = Box::into_raw(
        connect_with_media(config, deps, rx, Arc::clone(&media)).expect("the robot connects"),
    );
    unsafe {
        let id = reactor_robot_session_id(robot);
        assert_eq!(CStr::from_ptr(id).to_str().unwrap(), "sess_1");
        reactor_robot_free_string(id);

        let (mut video, mut audio) = (u64::MAX, u64::MAX);
        let status = reactor_robot_media_received(robot, &mut video, &mut audio);
        assert_eq!(status, REACTOR_ROBOT_OK);
        assert_eq!(
            (video, audio),
            (0, 0),
            "a robot that resumed nothing got media"
        );

        // What the transport counts as it decodes frames.
        media.video_frame();
        media.video_frame();
        media.audio_frame();
        let status = reactor_robot_media_received(robot, &mut video, &mut audio);
        assert_eq!(status, REACTOR_ROBOT_OK);
        assert_eq!((video, audio), (2, 1));

        assert_eq!(
            reactor_robot_media_received(robot, ptr::null_mut(), &mut audio),
            REACTOR_ROBOT_INVALID_ARGUMENT
        );
        assert_eq!(
            reactor_robot_media_received(ptr::null_mut(), &mut video, &mut audio),
            REACTOR_ROBOT_INVALID_ARGUMENT
        );
        assert!(reactor_robot_session_id(ptr::null_mut()).is_null());

        assert_eq!(reactor_robot_destroy(robot), 0);
    }
}

#[test]
fn a_camera_the_model_does_not_declare_fails_connect_with_its_status() {
    let (robot, _transport) = connect(
        RobotConfig::new(API_URL, "robot-echo")
            .with_local(true)
            .with_cameras(["elbow"]),
    );
    let (status, message) = robot.expect_err("connect fails");
    assert_eq!(status, REACTOR_ROBOT_UNKNOWN_CAMERA);
    assert!(message.contains("elbow"), "{message}");
}

#[test]
fn a_config_that_does_not_parse_fails_connect_before_any_network() {
    for (raw, expected) in [
        ("{not json", "not JSON"),
        ("[]", "JSON object"),
        (r#"{"api_url": "http://localhost"}"#, "model"),
        (
            r#"{"api_url": "http://localhost", "model": "m", "colour": 1}"#,
            "colour",
        ),
        (
            r#"{"api_url": "http://localhost", "model": "m", "mode": "batched"}"#,
            "batched",
        ),
        (
            r#"{"api_url": "http://localhost", "model": "m", "set": {"": 1}}"#,
            "needs a name",
        ),
        (
            r#"{"api_url": "http://localhost", "model": "m", "set": [1]}"#,
            "expected a map",
        ),
        (
            r#"{"api_url": "http://localhost", "model": "m", "readers": [""]}"#,
            "no name",
        ),
        (
            r#"{"api_url": "http://localhost", "model": "m", "reconnect": {"tries": 3}}"#,
            "reconnect: unknown field `tries`",
        ),
        (
            r#"{"api_url": "http://localhost", "model": "m", "reconnect": "yes"}"#,
            "reconnect must be true, false or an object",
        ),
        (
            r#"{"api_url": "http://localhost", "model": "m", "action_timeout_ms": -1}"#,
            "expected u64",
        ),
    ] {
        let config = CString::new(raw).unwrap();
        let mut connect: *mut ReactorRobotConnect = ptr::null_mut();
        let mut error = ptr::null_mut();
        unsafe {
            let status = reactor_robot_connect(config.as_ptr(), &mut connect, &mut error);
            assert_eq!(status, REACTOR_ROBOT_INVALID_ARGUMENT, "{raw}");
            assert!(connect.is_null());
            let message = take_message(error);
            assert!(message.contains(expected), "{raw}: {message}");
        }
    }
    unsafe {
        let mut error = ptr::null_mut();
        let config = CString::new(r#"{"api_url": "x", "model": "m"}"#).unwrap();
        assert_eq!(
            reactor_robot_connect(config.as_ptr(), ptr::null_mut(), &mut error),
            REACTOR_ROBOT_INVALID_ARGUMENT
        );
        assert!(take_message(error).contains("connect_out"));
        assert_eq!(
            reactor_robot_connect(ptr::null(), ptr::null_mut(), ptr::null_mut()),
            REACTOR_ROBOT_INVALID_ARGUMENT
        );
    }
}

#[test]
fn a_pending_connect_hands_out_its_robot_once() {
    let (connect, _transport) = start_connect(
        RobotConfig::new(API_URL, "robot-echo").with_local(true),
        None,
    );
    unsafe {
        let mut robot = ptr::null_mut();
        let mut error = ptr::null_mut();
        let status = reactor_robot_connect_wait(connect, 5_000, &mut robot, &mut error);
        assert_eq!(status, REACTOR_ROBOT_OK);
        assert!(!robot.is_null());
        assert!(error.is_null());

        let mut again = ptr::null_mut();
        let status = reactor_robot_connect_wait(connect, 0, &mut again, &mut error);
        assert_eq!(status, REACTOR_ROBOT_INVALID_ARGUMENT);
        assert!(again.is_null());
        assert!(take_message(error).contains("already taken"));

        // Freeing the connect leaves the robot it handed out alone.
        reactor_robot_connect_free(connect);
        let session = reactor_robot_session_id(robot);
        assert!(!session.is_null());
        reactor_robot_free_string(session);
        assert_eq!(reactor_robot_destroy(robot), 0);
    }
}

#[test]
fn a_failed_connect_reports_its_status_to_every_wait() {
    let (connect, _transport) = start_connect(
        RobotConfig::new(API_URL, "robot-echo")
            .with_local(true)
            .with_cameras(["elbow"]),
        None,
    );
    unsafe {
        for _ in 0..2 {
            let mut robot = ptr::null_mut();
            let mut error = ptr::null_mut();
            let status = reactor_robot_connect_wait(connect, 5_000, &mut robot, &mut error);
            assert_eq!(status, REACTOR_ROBOT_UNKNOWN_CAMERA);
            assert!(robot.is_null());
            assert!(take_message(error).contains("elbow"));
        }
        reactor_robot_connect_free(connect);
    }
}

#[test]
fn a_connect_still_trying_is_pending_until_it_is_cancelled() {
    let http = Arc::new(Unreachable(AtomicUsize::new(0)));
    let (connect, _transport) = start_connect(
        RobotConfig::new(API_URL, "robot-echo").with_local(true),
        Some(http.clone() as SharedHttp),
    );
    unsafe {
        let mut robot = ptr::null_mut();
        let mut error = ptr::null_mut();
        let status = reactor_robot_connect_wait(connect, 700, &mut robot, &mut error);
        assert_eq!(status, REACTOR_ROBOT_PENDING);
        assert!(take_message(error).contains("still running"));
        assert!(
            http.0.load(Ordering::SeqCst) > 1,
            "it tried again after the first refusal"
        );

        reactor_robot_connect_cancel(connect);
        reactor_robot_connect_cancel(ptr::null_mut());
        let mut error = ptr::null_mut();
        let status = reactor_robot_connect_wait(connect, 5_000, &mut robot, &mut error);
        assert_eq!(status, REACTOR_ROBOT_CANCELLED);
        assert!(robot.is_null());
        assert!(take_message(error).contains("cancelled"));

        reactor_robot_connect_free(connect);
        reactor_robot_connect_free(ptr::null_mut());
    }
}

#[test]
fn freeing_a_connect_still_running_cancels_it() {
    let http = Arc::new(Unreachable(AtomicUsize::new(0)));
    let (connect, _transport) = start_connect(
        RobotConfig::new(API_URL, "robot-echo").with_local(true),
        Some(http.clone() as SharedHttp),
    );
    std::thread::sleep(Duration::from_millis(100));
    unsafe { reactor_robot_connect_free(connect) };
    std::thread::sleep(Duration::from_millis(100));
    let tries = http.0.load(Ordering::SeqCst);
    std::thread::sleep(Duration::from_millis(1_000));
    assert_eq!(http.0.load(Ordering::SeqCst), tries, "nothing tries again");
}

/// `reactor_robot_connect_free` disconnects what the connect started exactly
/// once, wherever the connect stands. Freed long after it connected, the
/// robot nobody took is closed by free; freed at delays across the connect,
/// before the session starts, inside an attempt or as it completes, the
/// session it started is stopped once and never twice.
#[test]
fn freeing_a_connect_stops_the_session_it_started_exactly_once_wherever_it_stands() {
    let config = || RobotConfig::new(API_URL, "robot-echo").with_local(true);
    let mut delays: Vec<Option<Duration>> = vec![None];
    delays.extend((0..40).map(|i| Some(Duration::from_micros(i * 250))));
    for delay in delays {
        let runtime = Arc::new(LocalRuntime::default());
        let (connect, _transport) = start_connect(config(), Some(runtime.clone() as SharedHttp));
        match delay {
            // Long connected: its robot waits, unclaimed, for free to close.
            None => {
                wait_for("the session to start", || {
                    runtime.starts.load(Ordering::SeqCst) == 1
                });
                thread::sleep(Duration::from_millis(300));
            }
            Some(delay) => thread::sleep(delay),
        }
        unsafe { reactor_robot_connect_free(connect) };
        let started = || runtime.starts.load(Ordering::SeqCst);
        let stopped = || runtime.stops.load(Ordering::SeqCst);
        wait_for("every session started to stop", || stopped() >= started());
        thread::sleep(Duration::from_millis(50));
        assert!(started() <= 1, "{delay:?}: one session at most");
        assert_eq!(
            (started(), stopped()),
            (started(), started()),
            "{delay:?}: a session started is stopped exactly once"
        );
        if delay.is_none() {
            assert_eq!(stopped(), 1, "the unclaimed robot is disconnected");
        }
    }
}

#[test]
fn a_null_connect_or_robot_out_is_refused() {
    unsafe {
        let mut robot = ptr::null_mut();
        let mut error = ptr::null_mut();
        let status = reactor_robot_connect_wait(ptr::null_mut(), 0, &mut robot, &mut error);
        assert_eq!(status, REACTOR_ROBOT_INVALID_ARGUMENT);
        assert!(take_message(error).contains("connect is null"));

        let (connect, _transport) = start_connect(
            RobotConfig::new(API_URL, "robot-echo").with_local(true),
            None,
        );
        let status = reactor_robot_connect_wait(connect, 0, ptr::null_mut(), &mut error);
        assert_eq!(status, REACTOR_ROBOT_INVALID_ARGUMENT);
        assert!(take_message(error).contains("robot_out is null"));
        reactor_robot_connect_free(connect);
    }
}

/// What a capture's `on_done` was handed, copied out of the callback.
#[derive(Debug, Clone, PartialEq)]
struct Outcome {
    capture_time_us: i64,
    outcome: c_int,
    actions_capture_time_us: Option<i64>,
    answered_capture_time_us: i64,
    step: u64,
    episode_id: u64,
    message: String,
}

unsafe extern "C" fn record_outcome(raw: *const ReactorPendingOutcome, user_data: *mut c_void) {
    let outcomes = &*(user_data as *const Mutex<Vec<Outcome>>);
    let raw = &*raw;
    outcomes.lock().unwrap().push(Outcome {
        capture_time_us: raw.capture_time_us,
        outcome: raw.outcome,
        actions_capture_time_us: raw.actions.as_ref().map(|a| a.capture_time_us),
        answered_capture_time_us: raw.answered_capture_time_us,
        step: raw.step,
        episode_id: raw.episode_id,
        message: CStr::from_ptr(raw.message).to_str().unwrap().to_owned(),
    });
}

/// Sends an empty capture with `reactor_robot_send_pending`, its outcome
/// recorded in `outcomes`, and returns its stamp.
unsafe fn send_pending(robot: *mut ReactorRobot, outcomes: &Mutex<Vec<Outcome>>) -> i64 {
    let capture = reactor_robot_capture_begin(robot);
    let stamp = reactor_capture_time_us(capture);
    let mut error = ptr::null_mut();
    assert_eq!(
        reactor_robot_send_pending(
            robot,
            capture,
            Some(record_outcome),
            outcomes as *const _ as *mut c_void,
            &mut error,
        ),
        REACTOR_ROBOT_OK
    );
    stamp
}

fn outcome_of(outcomes: &Mutex<Vec<Outcome>>, stamp: i64) -> Outcome {
    wait_for("the capture's outcome", || {
        outcomes
            .lock()
            .unwrap()
            .iter()
            .any(|o| o.capture_time_us == stamp)
    });
    let outcomes = outcomes.lock().unwrap();
    let mine: Vec<_> = outcomes
        .iter()
        .filter(|o| o.capture_time_us == stamp)
        .collect();
    assert_eq!(mine.len(), 1, "on_done is called once per capture");
    mine[0].clone()
}

#[test]
fn each_capture_sent_pending_gets_its_native_outcome_through_the_c_abi() {
    let (robot, transport) = connected();
    // Leaked: the library may hold it until destroy returns.
    let outcomes: &'static Mutex<Vec<Outcome>> = Box::leak(Box::default());
    unsafe {
        // The model answers the newer of two captures: the older is skipped.
        let older = send_pending(robot, outcomes);
        thread::sleep(Duration::from_millis(1));
        let answered = send_pending(robot, outcomes);
        let mut message = actions(1);
        message["data"]["capture_time_us"] = json!(answered);
        transport.broadcast(message);
        let got = outcome_of(outcomes, answered);
        assert_eq!(got.outcome, REACTOR_PENDING_ACTIONS);
        assert_eq!(got.actions_capture_time_us, Some(answered));
        assert_eq!(got.message, "");
        let got = outcome_of(outcomes, older);
        assert_eq!(got.outcome, REACTOR_PENDING_SKIPPED);
        assert_eq!(got.answered_capture_time_us, answered);
        assert_eq!(got.actions_capture_time_us, None);

        // The policy fails on a capture's step.
        let failed = send_pending(robot, outcomes);
        transport.broadcast(json!({"type": "actions_failed", "data": {
            "step": 2, "capture_time_us": failed, "reason": "boom",
        }}));
        let got = outcome_of(outcomes, failed);
        assert_eq!(got.outcome, REACTOR_PENDING_FAILED);
        assert_eq!(got.step, 2);
        assert_eq!(got.message, "boom");

        // A chunk of an episode other than the one running is dropped.
        transport.broadcast(json!({"type": "episode_started", "data": {
            "episode_id": 1, "task": null, "seed": null, "metadata": {},
        }}));
        let other = send_pending(robot, outcomes);
        let mut message = actions(3);
        message["data"]["capture_time_us"] = json!(other);
        message["data"]["episode_id"] = json!(7);
        transport.broadcast(message);
        let got = outcome_of(outcomes, other);
        assert_eq!(got.outcome, REACTOR_PENDING_OTHER_EPISODE);
        assert_eq!(got.episode_id, 7);

        // A robot that loses its transport ends the captures still waiting.
        let lost = send_pending(robot, outcomes);
        transport
            .events
            .unbounded_send(PeerEvent::ConnectionStateChanged(
                PeerConnectionState::Failed,
            ))
            .unwrap();
        let got = outcome_of(outcomes, lost);
        assert_eq!(got.outcome, REACTOR_PENDING_DISCONNECTED);

        assert_eq!(reactor_robot_destroy(robot), 0);
    }
}
#[test]
fn send_pending_refuses_what_send_refuses_and_then_never_calls_back() {
    let (robot, _transport) = connected();
    let outcomes: &'static Mutex<Vec<Outcome>> = Box::leak(Box::default());
    unsafe {
        let mut error = ptr::null_mut();
        assert_eq!(
            reactor_robot_send_pending(
                robot,
                ptr::null_mut(),
                Some(record_outcome),
                outcomes as *const _ as *mut c_void,
                &mut error,
            ),
            REACTOR_ROBOT_INVALID_ARGUMENT
        );
        reactor_robot_free_string(error);

        // Sent, then the robot is destroyed: nothing calls back after that.
        let stamp = send_pending(robot, outcomes);
        assert_eq!(reactor_robot_destroy(robot), 0);
        thread::sleep(Duration::from_millis(50));
        assert!(outcomes
            .lock()
            .unwrap()
            .iter()
            .all(|o| o.capture_time_us != stamp));
    }
}

/// `(step, index, values, due_us)` of a row played.
type PlayedRow = (u64, usize, Vec<f64>, i64);

/// What the playback, hold and connection callbacks copied out of each call.
#[derive(Default)]
struct Followed {
    /// Each row played.
    rows: Mutex<Vec<PlayedRow>>,
    /// `(reason, last_step, detail)` of each hold.
    holds: Mutex<Vec<(String, i64, Option<String>)>>,
    /// `(state, attempt, session_id)` of each step of the connection.
    connection: Mutex<Vec<(String, u32, Option<String>)>>,
}

unsafe fn text(s: *const c_char) -> Option<String> {
    (!s.is_null()).then(|| CStr::from_ptr(s).to_str().unwrap().to_owned())
}

unsafe extern "C" fn play_row(row: *const ReactorRobotActionRow, user_data: *mut c_void) -> c_int {
    let followed = &*(user_data as *const Followed);
    let r = &*row;
    let values = std::slice::from_raw_parts(r.values, r.columns).to_vec();
    assert_eq!(r.rows, 2);
    followed
        .rows
        .lock()
        .unwrap()
        .push((r.step, r.index, values, r.due_us));
    REACTOR_ROBOT_ROW_PLAYED
}

unsafe extern "C" fn heard_hold(hold: *const ReactorRobotHold, user_data: *mut c_void) {
    let followed = &*(user_data as *const Followed);
    let h = &*hold;
    followed
        .holds
        .lock()
        .unwrap()
        .push((text(h.reason).unwrap(), h.last_step, text(h.detail)));
}

unsafe extern "C" fn heard_connection(
    event: *const ReactorRobotConnectionEvent,
    user_data: *mut c_void,
) {
    let followed = &*(user_data as *const Followed);
    let e = &*event;
    followed.connection.lock().unwrap().push((
        text(e.state).unwrap(),
        e.attempt,
        text(e.session_id),
    ));
}

/// An `actions` message of `step` with two rows, captured now on the robot's
/// clock, so both are due within 40 ms.
fn due_now(step: u64) -> Value {
    json!({"type": "actions", "data": {
        "step": step,
        "capture_time_us": reactor_robot_clock_now_us(),
        "chunk": [[step as f64, 0.5], [step as f64 + 0.25, 0.75]],
        "dt_ms": 20.0,
        "generate_ms": 4.0,
        "observation_age_ms": 6.0,
    }})
}

#[test]
fn a_robot_that_loses_its_connection_holds_reconnects_and_plays_on_through_the_c_abi() {
    let quick = ReconnectConfig {
        initial_ms: 5,
        max_ms: 20,
        max_attempts: None,
    };
    let (robot, transport) = connect(
        RobotConfig::new(API_URL, "robot-echo")
            .with_local(true)
            .with_action_timeout_ms(None)
            .with_reconnect(Some(quick)),
    );
    let robot = robot.expect("the robot connects");
    let followed = Box::new(Followed::default());
    let user_data = &*followed as *const Followed as *mut c_void;
    unsafe {
        assert_eq!(
            reactor_robot_execute(robot, Some(play_row), user_data),
            REACTOR_ROBOT_OK
        );
        assert_eq!(
            reactor_robot_on_hold(robot, Some(heard_hold), user_data),
            REACTOR_ROBOT_OK
        );
        assert_eq!(
            reactor_robot_on_connection(robot, Some(heard_connection), user_data),
            REACTOR_ROBOT_OK
        );
    }
    transport.broadcast(due_now(0));
    wait_for("the first chunk to play", || {
        followed.rows.lock().unwrap().len() == 2
    });
    {
        let rows = followed.rows.lock().unwrap();
        assert_eq!(
            (rows[0].0, rows[0].1, rows[0].2.clone()),
            (0, 0, vec![0.0, 0.5])
        );
        assert_eq!(
            (rows[1].0, rows[1].1, rows[1].2.clone()),
            (0, 1, vec![0.25, 0.75])
        );
        assert_eq!(rows[1].3 - rows[0].3, 20_000, "dt_ms apart");
    }
    assert_eq!(transport.joins.load(Ordering::SeqCst), 1);

    // The link drops: the robot holds, then comes back on the same session,
    // joined again.
    let _ = transport
        .events
        .unbounded_send(PeerEvent::ConnectionStateChanged(
            PeerConnectionState::Failed,
        ));
    wait_for("the reconnect", || {
        let connection = followed.connection.lock().unwrap();
        connection
            .last()
            .is_some_and(|(state, _, _)| state == "reconnected")
    });
    assert_eq!(
        *followed.holds.lock().unwrap(),
        [("disconnected".to_string(), 0, None)]
    );
    // The first connect's `connected` may come before the callback was set.
    let mut connection = followed.connection.lock().unwrap().clone();
    connection.retain(|(state, _, _)| state != "connected");
    assert_eq!(
        connection[0],
        ("disconnected".into(), 0, Some("sess_1".into()))
    );
    assert_eq!(connection[1].0, "reconnecting");
    assert_eq!(connection[1].1, 1);
    let back = connection.last().unwrap();
    assert_eq!(back.2.as_deref(), Some("sess_1"));
    assert_eq!(transport.joins.load(Ordering::SeqCst), 2);
    unsafe {
        let id = reactor_robot_session_id(robot);
        assert_eq!(text(id).as_deref(), Some("sess_1"));
        reactor_robot_free_string(id);
    }

    // The next chunk ends the hold and plays.
    transport.broadcast(due_now(1));
    wait_for("the chunk after the reconnect to play", || {
        followed.rows.lock().unwrap().len() == 4
    });
    assert_eq!(followed.holds.lock().unwrap().len(), 1);

    unsafe { assert_eq!(reactor_robot_destroy(robot), 0) };
    // No step of the connection is heard once the robot is gone.
    let heard = followed.connection.lock().unwrap().len();
    thread::sleep(Duration::from_millis(50));
    assert_eq!(followed.connection.lock().unwrap().len(), heard);
}

/// `reactor_robot_halted` of `robot`.
unsafe fn halted(robot: *mut ReactorRobot) -> bool {
    let mut halted = -1;
    assert_eq!(reactor_robot_halted(robot, &mut halted), REACTOR_ROBOT_OK);
    assert!(halted == 0 || halted == 1);
    halted == 1
}

#[test]
fn a_halted_robot_plays_no_row_until_it_resumes_through_the_c_abi() {
    let (robot, transport) = connected();
    let followed = Box::new(Followed::default());
    let user_data = &*followed as *const Followed as *mut c_void;
    // Bytes that are not UTF-8 never keep a robot moving.
    let detail = CString::new(b"stop \xff".to_vec()).unwrap();
    let mut quiet = -1;
    unsafe {
        reactor_robot_execute(robot, Some(play_row), user_data);
        reactor_robot_on_hold(robot, Some(heard_hold), user_data);
        assert!(!halted(robot));
        assert_eq!(
            reactor_robot_halt(robot, detail.as_ptr(), 5_000, &mut quiet),
            REACTOR_ROBOT_OK
        );
        assert_eq!(quiet, 1);
        assert!(halted(robot));
    }
    transport.broadcast(due_now(0));
    wait_for("the hold", || !followed.holds.lock().unwrap().is_empty());
    thread::sleep(Duration::from_millis(80));
    assert!(followed.rows.lock().unwrap().is_empty());

    unsafe {
        // Halting again is heard by nobody; the outcome need not be asked for.
        assert_eq!(
            reactor_robot_halt(robot, ptr::null(), 0, ptr::null_mut()),
            REACTOR_ROBOT_OK
        );
        assert_eq!(reactor_robot_resume(robot), REACTOR_ROBOT_OK);
        assert!(!halted(robot));
    }
    transport.broadcast(due_now(1));
    wait_for("the chunk after the resume to play", || {
        followed.rows.lock().unwrap().len() == 2
    });
    assert!(followed.rows.lock().unwrap().iter().all(|row| row.0 == 1));
    let holds = followed.holds.lock().unwrap().clone();
    assert_eq!(holds.len(), 1, "{holds:?}");
    assert_eq!(holds[0].0, "halted");
    assert_eq!(holds[0].2.as_deref(), Some("stop \u{fffd}"));
    unsafe { assert_eq!(reactor_robot_destroy(robot), 0) };
}

#[test]
fn the_playback_hold_and_connection_entry_points_refuse_null_arguments() {
    let (robot, _transport) = connected();
    unsafe {
        assert_eq!(
            reactor_robot_halt(ptr::null_mut(), ptr::null(), 0, ptr::null_mut()),
            REACTOR_ROBOT_INVALID_ARGUMENT
        );
        assert_eq!(
            reactor_robot_resume(ptr::null_mut()),
            REACTOR_ROBOT_INVALID_ARGUMENT
        );
        assert_eq!(
            reactor_robot_halted(ptr::null_mut(), &mut 0),
            REACTOR_ROBOT_INVALID_ARGUMENT
        );
        assert_eq!(
            reactor_robot_halted(robot, ptr::null_mut()),
            REACTOR_ROBOT_INVALID_ARGUMENT
        );
        assert_eq!(
            reactor_robot_execute(ptr::null_mut(), Some(play_row), ptr::null_mut()),
            REACTOR_ROBOT_INVALID_ARGUMENT
        );
        assert_eq!(
            reactor_robot_execute(robot, None, ptr::null_mut()),
            REACTOR_ROBOT_INVALID_ARGUMENT
        );
        assert_eq!(
            reactor_robot_on_hold(ptr::null_mut(), None, ptr::null_mut()),
            REACTOR_ROBOT_INVALID_ARGUMENT
        );
        assert_eq!(
            reactor_robot_on_connection(ptr::null_mut(), None, ptr::null_mut()),
            REACTOR_ROBOT_INVALID_ARGUMENT
        );
        // Null stops delivery.
        assert_eq!(
            reactor_robot_on_hold(robot, None, ptr::null_mut()),
            REACTOR_ROBOT_OK
        );
        assert_eq!(
            reactor_robot_on_connection(robot, None, ptr::null_mut()),
            REACTOR_ROBOT_OK
        );
        assert_eq!(reactor_robot_destroy(robot), 0);
    }
}

unsafe extern "C" fn heard_episode(boundary_json: *const c_char, user_data: *mut c_void) {
    let heard = &*(user_data as *const Mutex<Vec<Value>>);
    let text = CStr::from_ptr(boundary_json).to_str().unwrap();
    heard
        .lock()
        .unwrap()
        .push(serde_json::from_str(text).unwrap());
}

#[test]
fn the_episode_callback_hears_each_boundary_another_client_sends_once() {
    let (robot, transport) = connected();
    let heard: Box<Mutex<Vec<Value>>> = Box::default();
    let user_data = &*heard as *const Mutex<Vec<Value>> as *mut c_void;
    unsafe {
        assert_eq!(
            reactor_robot_on_episode(robot, Some(heard_episode), user_data),
            REACTOR_ROBOT_OK
        );
        assert_eq!(
            reactor_robot_on_episode(ptr::null_mut(), None, ptr::null_mut()),
            REACTOR_ROBOT_INVALID_ARGUMENT
        );
    }
    let started = json!({"type": "episode_started", "data": {
        "episode_id": 1, "task": "pick", "seed": 3, "metadata": {"scenario": "plate"},
    }});
    // Heard twice, as a sender hears its own start: handed once.
    transport.broadcast(started.clone());
    transport.broadcast(started);
    transport.broadcast(json!({"type": "episode_ended", "data": {
        "episode_id": 1, "result": "failure", "reason": "end_episode", "detail": "dropped",
        "steps": 4, "duration_ms": 900.0,
    }}));
    wait_for("both boundaries", || heard.lock().unwrap().len() >= 2);
    thread::sleep(Duration::from_millis(50));
    let heard_now = heard.lock().unwrap().clone();
    assert_eq!(heard_now.len(), 2, "{heard_now:?}");
    assert_eq!(heard_now[0]["type"], "episode_started");
    assert_eq!(heard_now[0]["metadata"]["scenario"], "plate");
    assert_eq!(heard_now[0]["seed"], 3);
    assert_eq!(heard_now[1]["type"], "episode_ended");
    assert_eq!(heard_now[1]["result"], "failure");
    assert_eq!(heard_now[1]["detail"], "dropped");
    unsafe {
        assert_eq!(reactor_robot_destroy(robot), 0);
    }
}

// ── Episodes in a row ────────────────────────────────────────────────────

use reactor_robot_ffi::{
    reactor_episodes_run_cancel, reactor_episodes_run_free, reactor_episodes_run_wait,
    reactor_robot_episodes_run, ReactorEpisodesRun,
};

/// What a C `before_each` does, and what it saw.
struct Scene {
    robot: *mut ReactorRobot,
    transport: Arc<PolicyTransport>,
    /// The index at which it stops the run, if any.
    stop_at: Option<usize>,
    /// Each index it was called with, and whether an episode ran then.
    calls: Mutex<Vec<(usize, bool)>>,
}

unsafe extern "C" fn set_the_scene(
    index: usize,
    error_out: *mut *const c_char,
    user_data: *mut c_void,
) -> c_int {
    let scene = &*(user_data as *const Scene);
    let running = scene.transport.episodes.lock().unwrap().1;
    scene.calls.lock().unwrap().push((index, running));
    // A blocking call of this library from inside before_each: it runs out of
    // the library's runtime, so this does not panic.
    let mut ended = -1;
    assert_eq!(
        reactor_robot_end_episode(scene.robot, 99, 1, &mut ended, ptr::null_mut()),
        REACTOR_ROBOT_OK
    );
    assert_eq!(ended, 0, "episode 99 never ran");
    if scene.stop_at == Some(index) {
        *error_out = c"the scene could not be reset".as_ptr();
        return 3;
    }
    0
}

/// Plays a policy that sends two chunks for each episode as it starts.
unsafe extern "C" fn play_episode(boundary_json: *const c_char, user_data: *mut c_void) {
    let transport = &*(user_data as *const PolicyTransport);
    let boundary: Value =
        serde_json::from_str(CStr::from_ptr(boundary_json).to_str().unwrap()).unwrap();
    if boundary["type"] == "episode_started" {
        let id = boundary["episode_id"].as_u64().unwrap();
        for step in [id * 10, id * 10 + 1] {
            let mut message = actions(step);
            message["data"]["episode_id"] = json!(id);
            transport.broadcast(message);
        }
    }
}

/// Runs `count` episodes of `robot` in a row, with `scene` as `before_each`,
/// and returns the status, the results (the episodes that finished, also on
/// error) and the error message, empty on success.
unsafe fn run_episodes(
    robot: *mut ReactorRobot,
    count: usize,
    scene: &Scene,
) -> (c_int, String, String) {
    let start = CString::new(r#"{"task": "pick the cube"}"#).unwrap();
    let mut run: *mut ReactorEpisodesRun = ptr::null_mut();
    assert_eq!(
        reactor_robot_episodes_run(
            robot,
            start.as_ptr(),
            count,
            2,
            Some(set_the_scene),
            scene as *const Scene as *mut c_void,
            &mut run,
            ptr::null_mut()
        ),
        REACTOR_ROBOT_OK
    );
    let (mut results, mut error): (*mut c_char, *mut c_char) = (ptr::null_mut(), ptr::null_mut());
    let status = reactor_episodes_run_wait(run, -1, &mut results, &mut error);
    reactor_episodes_run_free(run);
    let results = take_message(results);
    if status == REACTOR_ROBOT_OK {
        assert!(error.is_null());
        (status, results, String::new())
    } else {
        (status, results, take_message(error))
    }
}

/// A connected robot whose policy sends two chunks of each episode it
/// starts, with an actions callback set, so each chunk counts as a step.
fn playing() -> (*mut ReactorRobot, Arc<PolicyTransport>, Box<Seen>) {
    let (robot, transport) = connected();
    let seen = Box::new(Seen::default());
    unsafe {
        assert_eq!(
            reactor_robot_on_actions(robot, Some(record), &*seen as *const Seen as *mut c_void),
            REACTOR_ROBOT_OK
        );
        assert_eq!(
            reactor_robot_on_episode(
                robot,
                Some(play_episode),
                Arc::as_ptr(&transport) as *mut c_void
            ),
            REACTOR_ROBOT_OK
        );
    }
    (robot, transport, seen)
}

fn sent_commands(transport: &PolicyTransport) -> Vec<String> {
    transport
        .sent
        .lock()
        .unwrap()
        .iter()
        .map(|m| m["type"].as_str().unwrap().to_string())
        .collect()
}

#[test]
fn episodes_run_in_a_row_through_the_c_abi_with_the_scene_set_before_each() {
    let (robot, transport, _seen) = playing();
    let scene = Scene {
        robot,
        transport: Arc::clone(&transport),
        stop_at: None,
        calls: Mutex::default(),
    };
    let (status, results, message) = unsafe { run_episodes(robot, 3, &scene) };
    assert_eq!(status, REACTOR_ROBOT_OK, "{message}");
    let results: Vec<Value> = serde_json::from_str(&results).unwrap();
    assert_eq!(
        results
            .iter()
            .map(|r| (r["episode_id"].clone(), r["reached_max_steps"].clone()))
            .collect::<Vec<_>>(),
        [
            (json!(1), json!(true)),
            (json!(2), json!(true)),
            (json!(3), json!(true))
        ]
    );
    assert!(results
        .iter()
        .all(|r| r["result"].is_string() && r["steps"].is_u64()));
    // Each scene is set while no episode runs, before its episode starts.
    assert_eq!(
        *scene.calls.lock().unwrap(),
        [(0, false), (1, false), (2, false)]
    );
    assert_eq!(
        sent_commands(&transport),
        ["start_episode", "end_episode"].repeat(3)
    );
    assert_eq!(
        transport.sent.lock().unwrap()[0],
        json!({"type": "start_episode", "data": {"task": "pick the cube"}})
    );
    unsafe { assert_eq!(reactor_robot_destroy(robot), 0) };
}

#[test]
fn a_before_each_that_returns_non_zero_stops_the_run_before_its_episode_starts() {
    let (robot, transport, _seen) = playing();
    let scene = Scene {
        robot,
        transport: Arc::clone(&transport),
        stop_at: Some(1),
        calls: Mutex::default(),
    };
    let (status, results, message) = unsafe { run_episodes(robot, 3, &scene) };
    assert_eq!(status, REACTOR_ROBOT_CANCELLED);
    assert_eq!(
        message,
        "before_each(1) stopped the run: the scene could not be reset"
    );
    // Episode 1 finished before the run stopped: it is kept.
    let results: Vec<Value> = serde_json::from_str(&results).unwrap();
    assert_eq!(results.len(), 1);
    assert_eq!(results[0]["episode_id"], json!(1));
    assert_eq!(*scene.calls.lock().unwrap(), [(0, false), (1, false)]);
    assert_eq!(sent_commands(&transport), ["start_episode", "end_episode"]);
    unsafe { assert_eq!(reactor_robot_destroy(robot), 0) };
}

unsafe extern "C" fn stop_silently(_: usize, _: *mut *const c_char, _: *mut c_void) -> c_int {
    -1
}

#[test]
fn the_episodes_run_entry_points_refuse_what_they_cannot_take() {
    let (robot, transport) = connected();
    unsafe {
        let mut run: *mut ReactorEpisodesRun = ptr::null_mut();
        let mut error: *mut c_char = ptr::null_mut();
        let bad = CString::new(r#"{"speed": 2}"#).unwrap();
        assert_eq!(
            reactor_robot_episodes_run(
                robot,
                bad.as_ptr(),
                1,
                -1,
                None,
                ptr::null_mut(),
                &mut run,
                &mut error
            ),
            REACTOR_ROBOT_INVALID_ARGUMENT
        );
        assert!(!take_message(error).is_empty());
        assert!(run.is_null());
        assert_eq!(
            reactor_robot_episodes_run(
                ptr::null_mut(),
                ptr::null(),
                1,
                -1,
                None,
                ptr::null_mut(),
                &mut run,
                ptr::null_mut()
            ),
            REACTOR_ROBOT_INVALID_ARGUMENT
        );
        assert_eq!(
            reactor_robot_episodes_run(
                robot,
                ptr::null(),
                1,
                -1,
                None,
                ptr::null_mut(),
                ptr::null_mut(),
                ptr::null_mut()
            ),
            REACTOR_ROBOT_INVALID_ARGUMENT
        );
        let mut results: *mut c_char = ptr::null_mut();
        assert_eq!(
            reactor_episodes_run_wait(ptr::null_mut(), -1, &mut results, ptr::null_mut()),
            REACTOR_ROBOT_INVALID_ARGUMENT
        );
        reactor_episodes_run_free(ptr::null_mut());

        // No message from before_each: the status it returned is named.
        assert_eq!(
            reactor_robot_episodes_run(
                robot,
                ptr::null(),
                2,
                -1,
                Some(stop_silently),
                ptr::null_mut(),
                &mut run,
                ptr::null_mut()
            ),
            REACTOR_ROBOT_OK
        );
        let mut error: *mut c_char = ptr::null_mut();
        assert_eq!(
            reactor_episodes_run_wait(run, -1, &mut results, &mut error),
            REACTOR_ROBOT_CANCELLED
        );
        assert_eq!(
            take_message(error),
            "before_each(0) stopped the run: it returned -1"
        );
        assert_eq!(take_message(results), "[]", "no episode finished");
        // Waited on to its end, it is not run again.
        assert_eq!(
            reactor_episodes_run_wait(run, -1, &mut results, ptr::null_mut()),
            REACTOR_ROBOT_INVALID_ARGUMENT
        );
        reactor_episodes_run_free(run);
        assert!(transport.sent.lock().unwrap().is_empty());

        // Zero episodes: nothing to run, an empty array.
        assert_eq!(
            reactor_robot_episodes_run(
                robot,
                ptr::null(),
                0,
                -1,
                None,
                ptr::null_mut(),
                &mut run,
                ptr::null_mut()
            ),
            REACTOR_ROBOT_OK
        );
        assert_eq!(
            reactor_episodes_run_wait(run, -1, &mut results, ptr::null_mut()),
            REACTOR_ROBOT_OK
        );
        assert_eq!(take_message(results), "[]");
        reactor_episodes_run_free(run);
        assert_eq!(reactor_robot_destroy(robot), 0);
    }
}

#[test]
fn a_destroyed_robot_calls_no_before_each_and_stops_the_run() {
    let (robot, transport, _seen) = playing();
    let scene = Scene {
        robot,
        transport: Arc::clone(&transport),
        stop_at: None,
        calls: Mutex::default(),
    };
    unsafe {
        let mut run: *mut ReactorEpisodesRun = ptr::null_mut();
        assert_eq!(
            reactor_robot_episodes_run(
                robot,
                ptr::null(),
                2,
                2,
                Some(set_the_scene),
                &scene as *const Scene as *mut c_void,
                &mut run,
                ptr::null_mut()
            ),
            REACTOR_ROBOT_OK
        );
        // The run holds the robot on its own; destroy closes the robot's
        // gate, so no before_each is called after.
        assert_eq!(reactor_robot_destroy(robot), 0);
        let (mut results, mut error): (*mut c_char, *mut c_char) =
            (ptr::null_mut(), ptr::null_mut());
        assert_eq!(
            reactor_episodes_run_wait(run, -1, &mut results, &mut error),
            REACTOR_ROBOT_NOT_CONNECTED
        );
        assert!(take_message(error).contains("destroyed"));
        assert_eq!(take_message(results), "[]");
        reactor_episodes_run_free(run);
    }
    assert!(scene.calls.lock().unwrap().is_empty());
    assert!(transport.sent.lock().unwrap().is_empty());
}

#[test]
fn a_run_waited_on_in_slices_and_cancelled_ends_its_episode_as_aborted() {
    let (robot, transport, _seen) = playing();
    unsafe {
        let mut run: *mut ReactorEpisodesRun = ptr::null_mut();
        // No step limit: only the cancel ends the episode.
        assert_eq!(
            reactor_robot_episodes_run(
                robot,
                ptr::null(),
                3,
                -1,
                None,
                ptr::null_mut(),
                &mut run,
                ptr::null_mut()
            ),
            REACTOR_ROBOT_OK
        );
        let (mut results, mut error): (*mut c_char, *mut c_char) =
            (ptr::null_mut(), ptr::null_mut());
        // Each short wait moves the run on and returns PENDING, results
        // untouched, until episode 1 runs.
        let deadline = Instant::now() + Duration::from_secs(5);
        while !transport.episodes.lock().unwrap().1 {
            assert!(Instant::now() < deadline, "timed out waiting for episode 1");
            assert_eq!(
                reactor_episodes_run_wait(run, 10, &mut results, &mut error),
                REACTOR_ROBOT_PENDING
            );
            assert!(results.is_null());
            take_message(error);
            error = ptr::null_mut();
        }
        reactor_episodes_run_cancel(run);
        assert_eq!(
            reactor_episodes_run_wait(run, -1, &mut results, &mut error),
            REACTOR_ROBOT_CANCELLED
        );
        assert!(take_message(error).contains("cancelled"));
        assert_eq!(take_message(results), "[]");
        reactor_episodes_run_free(run);
        reactor_episodes_run_cancel(ptr::null_mut());
    }
    assert_eq!(sent_commands(&transport), ["start_episode", "end_episode"]);
    assert_eq!(
        transport.sent.lock().unwrap()[1]["data"],
        json!({"episode_id": 1.0, "result": "aborted"})
    );
    assert!(!transport.episodes.lock().unwrap().1, "episode 1 ended");
    unsafe { assert_eq!(reactor_robot_destroy(robot), 0) };
}

#[test]
fn a_cancel_from_another_thread_ends_a_run_another_thread_waits_on() {
    let (robot, transport, _seen) = playing();
    unsafe {
        let mut run: *mut ReactorEpisodesRun = ptr::null_mut();
        assert_eq!(
            reactor_robot_episodes_run(
                robot,
                ptr::null(),
                3,
                -1,
                None,
                ptr::null_mut(),
                &mut run,
                ptr::null_mut()
            ),
            REACTOR_ROBOT_OK
        );
        let address = run as usize;
        let canceller = {
            let transport = Arc::clone(&transport);
            thread::spawn(move || {
                wait_for("episode 1", || transport.episodes.lock().unwrap().1);
                reactor_episodes_run_cancel(address as *mut ReactorEpisodesRun);
            })
        };
        let (mut results, mut error): (*mut c_char, *mut c_char) =
            (ptr::null_mut(), ptr::null_mut());
        assert_eq!(
            reactor_episodes_run_wait(run, -1, &mut results, &mut error),
            REACTOR_ROBOT_CANCELLED
        );
        canceller.join().unwrap();
        take_message(error);
        assert_eq!(take_message(results), "[]");
        reactor_episodes_run_free(run);
    }
    assert_eq!(sent_commands(&transport), ["start_episode", "end_episode"]);
    assert_eq!(
        transport.sent.lock().unwrap()[1]["data"]["result"],
        json!("aborted")
    );
    unsafe { assert_eq!(reactor_robot_destroy(robot), 0) };
}
