//! The robot's run through its C ABI: the readers that feed the loop, the
//! fields set, and the waits on a run and on a set, called as a host calls
//! them against a runtime played in-process ([`robot_runtime`]).

#[path = "support/robot_runtime.rs"]
mod robot_runtime;

use robot_runtime::*;

// ── The loop, its readers and the fields set ────────────────────────────

/// What a C reader hands back, and how it was called.
#[derive(Default)]
struct Reader {
    /// The frame it hands back, kept readable between calls.
    pixels: Mutex<Vec<u8>>,
    /// The state it hands back, kept readable between calls.
    state: Mutex<CString>,
    /// What it returns.
    status: Mutex<c_int>,
    calls: AtomicUsize,
    inside: AtomicBool,
    block: AtomicBool,
    release: AtomicBool,
}

impl Reader {
    fn new(status: c_int) -> Arc<Reader> {
        Arc::new(Reader {
            pixels: Mutex::new(vec![5; 2 * 2 * 3]),
            state: Mutex::new(CString::new(r#"{"q": [0.5]}"#).unwrap()),
            status: Mutex::new(status),
            ..Reader::default()
        })
    }

    fn enter(&self) -> c_int {
        self.inside.store(true, Ordering::SeqCst);
        while self.block.load(Ordering::SeqCst) && !self.release.load(Ordering::SeqCst) {
            thread::sleep(Duration::from_millis(1));
        }
        self.calls.fetch_add(1, Ordering::SeqCst);
        self.inside.store(false, Ordering::SeqCst);
        *self.status.lock().unwrap()
    }
}

unsafe extern "C" fn read_scene(frame: *mut ReactorRobotFrame, user_data: *mut c_void) -> c_int {
    let reader = &*(user_data as *const Reader);
    let status = reader.enter();
    let pixels = reader.pixels.lock().unwrap();
    *frame = ReactorRobotFrame {
        format: REACTOR_PIXEL_FORMAT_RGB8,
        width: 2,
        height: 2,
        data: pixels.as_ptr(),
        len: pixels.len(),
    };
    status
}

unsafe extern "C" fn read_state(json: *mut *const c_char, user_data: *mut c_void) -> c_int {
    let reader = &*(user_data as *const Reader);
    let status = reader.enter();
    *json = reader.state.lock().unwrap().as_ptr();
    status
}

/// Reads `reactor_robot_run_stats` of `robot`.
unsafe fn run_stats(robot: *mut ReactorRobot) -> Value {
    let mut json = ptr::null_mut();
    let mut error = ptr::null_mut();
    assert_eq!(
        reactor_robot_run_stats(robot, &mut json, &mut error),
        REACTOR_ROBOT_OK
    );
    let stats = serde_json::from_str(CStr::from_ptr(json).to_str().unwrap()).unwrap();
    reactor_robot_free_string(json);
    stats
}

#[test]
fn the_c_readers_feed_the_loop_until_it_stops() {
    let (robot, transport) = connected();
    let scene = Reader::new(1);
    let state = Reader::new(1);
    unsafe {
        assert_eq!(run_stats(robot), Value::Null, "nothing ran yet");
        let mut error = ptr::null_mut();
        // No reader yet, and no rate from this model.
        assert_eq!(
            reactor_robot_start(robot, 50.0, &mut error),
            REACTOR_ROBOT_INVALID_ARGUMENT
        );
        assert!(take_message(error).contains("no camera or state reader"));

        let name = CString::new("scene").unwrap();
        assert_eq!(
            reactor_robot_camera(
                robot,
                name.as_ptr(),
                Some(read_scene),
                Arc::as_ptr(&scene) as *mut c_void,
                ptr::null_mut(),
            ),
            REACTOR_ROBOT_OK
        );
        assert_eq!(
            reactor_robot_state(
                robot,
                Some(read_state),
                Arc::as_ptr(&state) as *mut c_void,
                ptr::null_mut(),
            ),
            REACTOR_ROBOT_OK
        );
        let mut error = ptr::null_mut();
        assert_eq!(
            reactor_robot_start(robot, 0.0, &mut error),
            REACTOR_ROBOT_INVALID_ARGUMENT,
            "0 asks for the model's rate, which it does not state"
        );
        assert!(take_message(error).contains("pass hz"));
        assert_eq!(
            reactor_robot_start(robot, 100.0, ptr::null_mut()),
            REACTOR_ROBOT_OK
        );
        let mut error = ptr::null_mut();
        assert_eq!(
            reactor_robot_start(robot, 100.0, &mut error),
            REACTOR_ROBOT_INVALID_ARGUMENT
        );
        assert!(take_message(error).contains("already runs"));

        wait_for("five observations", || {
            transport
                .sent
                .lock()
                .unwrap()
                .iter()
                .filter(|m| m["type"] == "observe")
                .count()
                >= 5
        });
        let observe = transport
            .sent
            .lock()
            .unwrap()
            .iter()
            .find(|m| m["type"] == "observe")
            .cloned()
            .unwrap();
        assert_eq!(observe["data"]["state"], json!({"q": [0.5]}));
        let stats = run_stats(robot);
        assert_eq!(stats["running"], json!(true));
        assert_eq!(stats["hz"], json!(100.0));
        assert_eq!(stats["readers"][0]["kind"], "camera");
        assert_eq!(stats["readers"][0]["name"], "scene");
        assert_eq!(stats["readers"][1]["kind"], "state");
        assert_eq!(stats["readers"][1]["name"], Value::Null);
        assert!(stats["readers"][0]["read"].as_u64().unwrap() > 0);

        assert_eq!(reactor_robot_stop(robot), REACTOR_ROBOT_OK);
        wait_for("the run to end", || {
            run_stats(robot)["running"] == json!(false)
        });

        // A reader that fails is counted, and the run goes on.
        *scene.status.lock().unwrap() = -1;
        *state.status.lock().unwrap() = 0;
        assert_eq!(
            reactor_robot_start(robot, 100.0, ptr::null_mut()),
            REACTOR_ROBOT_OK
        );
        wait_for("a failed read", || {
            run_stats(robot)["readers"][0]["failed"].as_u64().unwrap() > 0
        });
        assert_eq!(run_stats(robot)["readers"][0]["read"], json!(0));
        assert_eq!(reactor_robot_destroy(robot), 0);
    }
}

#[test]
fn destroy_waits_for_a_reader_in_flight_and_none_reads_after() {
    let (robot, _transport) = connected();
    let scene = Reader::new(1);
    scene.block.store(true, Ordering::SeqCst);
    unsafe {
        let name = CString::new("scene").unwrap();
        reactor_robot_camera(
            robot,
            name.as_ptr(),
            Some(read_scene),
            Arc::as_ptr(&scene) as *mut c_void,
            ptr::null_mut(),
        );
        assert_eq!(
            reactor_robot_start(robot, 100.0, ptr::null_mut()),
            REACTOR_ROBOT_OK
        );
    }
    wait_for("the reader to be entered", || {
        scene.inside.load(Ordering::SeqCst)
    });
    let robot_addr = robot as usize;
    let returned = Arc::new(AtomicBool::new(false));
    let flag = returned.clone();
    let destroyer = thread::spawn(move || {
        let status = unsafe { reactor_robot_destroy(robot_addr as *mut ReactorRobot) };
        flag.store(true, Ordering::SeqCst);
        status
    });
    thread::sleep(Duration::from_millis(200));
    assert!(
        !returned.load(Ordering::SeqCst),
        "destroy returned while a reader was still running"
    );
    scene.release.store(true, Ordering::SeqCst);
    assert_eq!(destroyer.join().unwrap(), 0);
    let calls = scene.calls.load(Ordering::SeqCst);
    thread::sleep(Duration::from_millis(100));
    assert_eq!(scene.calls.load(Ordering::SeqCst), calls, "no read after 0");
}

#[test]
fn a_reader_for_a_camera_the_model_lacks_fails_the_connect_naming_its_cameras() {
    let registration = Registration {
        readers: vec!["elbow".into()],
        fields: vec![],
    };
    let config = RobotConfig::new(API_URL, "robot-echo").with_local(true);
    let (connect, _transport) = start_registered(config, &registration, None);
    unsafe {
        let mut robot = ptr::null_mut();
        let mut error = ptr::null_mut();
        let status = reactor_robot_connect_wait(connect, 5_000, &mut robot, &mut error);
        assert_eq!(status, REACTOR_ROBOT_UNKNOWN_CAMERA);
        assert!(robot.is_null());
        let message = take_message(error);
        assert!(
            message.contains(r#"no camera "elbow"; its cameras are ["scene"]"#),
            "{message}"
        );
        reactor_robot_connect_free(connect);
    }
}

#[test]
fn fields_named_in_the_config_are_set_as_it_connects_and_set_sends_more() {
    let registration = Registration {
        readers: vec!["scene".into()],
        fields: vec![("task".into(), json!("pick the cube"))],
    };
    let config = RobotConfig::new(API_URL, "robot-echo").with_local(true);
    let (connect, transport) = start_registered(config, &registration, None);
    unsafe {
        let mut robot = ptr::null_mut();
        let status = reactor_robot_connect_wait(connect, 5_000, &mut robot, ptr::null_mut());
        assert_eq!(status, REACTOR_ROBOT_OK);
        reactor_robot_connect_free(connect);
        let sets = || -> Vec<Value> {
            transport
                .sent
                .lock()
                .unwrap()
                .iter()
                .filter(|m| m["type"] == "set_task")
                .map(|m| m["data"].clone())
                .collect()
        };
        assert_eq!(sets(), [json!({"task": "pick the cube"})]);

        let fields = CString::new(r#"{"task": "place it"}"#).unwrap();
        assert_eq!(
            reactor_robot_set(robot, fields.as_ptr(), ptr::null_mut()),
            REACTOR_ROBOT_OK
        );
        assert_eq!(sets().last(), Some(&json!({"task": "place it"})));

        for (raw, status, expected) in [
            ("[1]", REACTOR_ROBOT_INVALID_ARGUMENT, "JSON object"),
            (r#"{"": 1}"#, REACTOR_ROBOT_INVALID_ARGUMENT, "needs a name"),
            (r#"{"color": "red"}"#, REACTOR_ROBOT_CORE_ERROR, "set_color"),
        ] {
            let fields = CString::new(raw).unwrap();
            let mut error = ptr::null_mut();
            assert_eq!(
                reactor_robot_set(robot, fields.as_ptr(), &mut error),
                status,
                "{raw}"
            );
            let message = take_message(error);
            assert!(message.contains(expected), "{raw}: {message}");
        }
        assert_eq!(reactor_robot_destroy(robot), 0);
    }
}

#[test]
fn the_run_entry_points_refuse_null_arguments() {
    unsafe {
        let mut error = ptr::null_mut();
        let name = CString::new("scene").unwrap();
        assert_eq!(
            reactor_robot_camera(
                ptr::null_mut(),
                name.as_ptr(),
                Some(read_scene),
                ptr::null_mut(),
                &mut error
            ),
            REACTOR_ROBOT_INVALID_ARGUMENT
        );
        assert!(take_message(error).contains("robot"));
        assert_eq!(
            reactor_robot_state(
                ptr::null_mut(),
                Some(read_state),
                ptr::null_mut(),
                ptr::null_mut()
            ),
            REACTOR_ROBOT_INVALID_ARGUMENT
        );
        assert_eq!(
            reactor_robot_start(ptr::null_mut(), 10.0, ptr::null_mut()),
            REACTOR_ROBOT_INVALID_ARGUMENT
        );
        assert_eq!(
            reactor_robot_stop(ptr::null_mut()),
            REACTOR_ROBOT_INVALID_ARGUMENT
        );
        assert_eq!(
            reactor_robot_run_stats(ptr::null_mut(), ptr::null_mut(), ptr::null_mut()),
            REACTOR_ROBOT_INVALID_ARGUMENT
        );
        assert_eq!(
            reactor_robot_set(ptr::null_mut(), name.as_ptr(), ptr::null_mut()),
            REACTOR_ROBOT_INVALID_ARGUMENT
        );
    }
    let (robot, _transport) = connected();
    unsafe {
        let mut error = ptr::null_mut();
        let name = CString::new("scene").unwrap();
        assert_eq!(
            reactor_robot_camera(robot, name.as_ptr(), None, ptr::null_mut(), &mut error),
            REACTOR_ROBOT_INVALID_ARGUMENT
        );
        assert!(take_message(error).contains("callback"));
        assert_eq!(
            reactor_robot_camera(
                robot,
                ptr::null(),
                Some(read_scene),
                ptr::null_mut(),
                ptr::null_mut()
            ),
            REACTOR_ROBOT_INVALID_ARGUMENT
        );
        assert_eq!(
            reactor_robot_run_stats(robot, ptr::null_mut(), ptr::null_mut()),
            REACTOR_ROBOT_INVALID_ARGUMENT
        );
        assert_eq!(reactor_robot_destroy(robot), 0);
    }
}

#[test]
fn a_stopped_run_still_runs_until_its_last_tick_ends_and_run_wait_waits_for_that() {
    let (robot, _transport) = connected();
    let scene = Reader::new(1);
    scene.block.store(true, Ordering::SeqCst);
    unsafe {
        let name = CString::new("scene").unwrap();
        reactor_robot_camera(
            robot,
            name.as_ptr(),
            Some(read_scene),
            Arc::as_ptr(&scene) as *mut c_void,
            ptr::null_mut(),
        );
        let mut error = ptr::null_mut();
        assert_eq!(
            reactor_robot_run_wait(robot, 0, &mut error),
            REACTOR_ROBOT_OK,
            "nothing ran: nothing to wait for"
        );
        // At 0.5 Hz a tick waits a second for its reader, which is held.
        assert_eq!(
            reactor_robot_start(robot, 0.5, ptr::null_mut()),
            REACTOR_ROBOT_OK
        );
        wait_for("the reader to be entered", || {
            scene.inside.load(Ordering::SeqCst)
        });
        assert_eq!(reactor_robot_stop(robot), REACTOR_ROBOT_OK);
        assert_eq!(
            run_stats(robot)["running"],
            json!(true),
            "asked to stop, its tick still runs"
        );
        let mut error = ptr::null_mut();
        assert_eq!(
            reactor_robot_run_wait(robot, 50, &mut error),
            REACTOR_ROBOT_PENDING
        );
        assert!(take_message(error).contains("still running"));

        scene.release.store(true, Ordering::SeqCst);
        assert_eq!(
            reactor_robot_run_wait(robot, 5_000, ptr::null_mut()),
            REACTOR_ROBOT_OK
        );
        let stats = run_stats(robot);
        assert_eq!(stats["running"], json!(false));
        assert_eq!(stats["readers"][0]["read"], json!(1), "{stats}");
        assert_eq!(stats["sent"], json!(1), "the held tick sent: {stats}");
        assert_eq!(
            reactor_robot_run_wait(ptr::null_mut(), 0, ptr::null_mut()),
            REACTOR_ROBOT_INVALID_ARGUMENT
        );
        assert_eq!(reactor_robot_destroy(robot), 0);
    }
}

#[test]
fn a_set_begun_through_the_c_abi_waits_its_turn_and_cancels_at_once() {
    let (robot, transport) = connected();
    let sets = || -> Vec<Value> {
        transport
            .sent
            .lock()
            .unwrap()
            .iter()
            .filter(|m| m["type"] == "set_task")
            .map(|m| m["data"]["task"].clone())
            .collect()
    };
    unsafe {
        transport.hold_set.store(true, Ordering::SeqCst);
        let pick = CString::new(r#"{"task": "pick"}"#).unwrap();
        let place = CString::new(r#"{"task": "place"}"#).unwrap();
        let mut first = ptr::null_mut();
        let mut second = ptr::null_mut();
        assert_eq!(
            reactor_robot_set_begin(robot, pick.as_ptr(), &mut first, ptr::null_mut()),
            REACTOR_ROBOT_OK
        );
        assert_eq!(
            reactor_robot_set_begin(robot, place.as_ptr(), &mut second, ptr::null_mut()),
            REACTOR_ROBOT_OK
        );
        wait_for("the first set to reach the model", || sets().len() == 1);
        let mut error = ptr::null_mut();
        assert_eq!(
            reactor_robot_set_wait(first, 50, &mut error),
            REACTOR_ROBOT_PENDING
        );
        take_message(error);
        assert_eq!(sets(), [json!("pick")], "the second waits its turn");

        // Cancelled, the first stops waiting for its answer, still held, and
        // the second goes.
        reactor_robot_set_cancel(first);
        let mut error = ptr::null_mut();
        assert_eq!(
            reactor_robot_set_wait(first, 5_000, &mut error),
            REACTOR_ROBOT_CANCELLED
        );
        take_message(error);
        assert_eq!(
            reactor_robot_set_wait(second, 5_000, ptr::null_mut()),
            REACTOR_ROBOT_OK
        );
        assert_eq!(sets(), [json!("pick"), json!("place")]);
        reactor_robot_set_free(first);
        reactor_robot_set_free(second);

        let mut set = ptr::null_mut();
        let mut error = ptr::null_mut();
        let not_object = CString::new("[1]").unwrap();
        assert_eq!(
            reactor_robot_set_begin(robot, not_object.as_ptr(), &mut set, &mut error),
            REACTOR_ROBOT_INVALID_ARGUMENT
        );
        assert!(set.is_null());
        assert!(take_message(error).contains("JSON object"));
        assert_eq!(
            reactor_robot_set_wait(ptr::null_mut(), 0, ptr::null_mut()),
            REACTOR_ROBOT_INVALID_ARGUMENT
        );
        reactor_robot_set_cancel(ptr::null_mut());
        reactor_robot_set_free(ptr::null_mut());
        assert_eq!(reactor_robot_destroy(robot), 0);
    }
}
