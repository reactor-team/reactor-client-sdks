"""What a `Robot` registers — its cameras, its state, its actions callback and
the model's fields — as calls, as decorators or in one call, and the run that
reads them, against a faked `libreactor_robot`.

The fake implements the part of the robot's C ABI a connect, the readers, a
set and a run go through. Its run ticks on a thread of its own and calls each
reader through the real ctypes callback and `ReactorRobotFrame` struct,
copying what the reader hands back as the library does, and delivers actions
through the real actions callback. It checks the cameras with a reader as the
library does as it connects: against the model's, `scene` and `wrist`.
"""

from __future__ import annotations

import concurrent.futures
import ctypes
import json
import threading
import time
from typing import Any

import numpy as np
import pytest

from reactor_sdk import _ffi
from reactor_sdk.robot import (
    Actions,
    InvalidArgumentError,
    NotConnectedError,
    ReaderStats,
    Robot,
    RobotError,
    RunStats,
    UnknownCameraError,
)
from reactor_sdk.robot import _robot as robot_module

MODEL_CAMERAS = ["scene", "wrist"]


def _value(arg: Any) -> Any:
    return arg.value if hasattr(arg, "value") else arg


class FakeRobotLib:
    def __init__(self) -> None:
        self.configs: list[dict[str, Any]] = []
        self.cameras: dict[str, Any] = {}
        self.state: Any = None
        self.sets: list[dict[str, Any]] = []
        self.set_status = _ffi.ROBOT_OK
        # The sets begun, by id: each sent at once, its answer held when
        # `hold_next_set` was set.
        self.set_ops: dict[int, dict[str, Any]] = {}
        self.hold_next_set = False
        self.set_begun = threading.Event()
        self.start_status = _ffi.ROBOT_OK
        self.started_hz: list[float] = []
        self.actions_callback: Any = None
        self.destroy_status = 0
        self.destroyed: list[int] = []
        # What the run read, tick after tick.
        self.frames: list[dict[str, tuple[int, int, bytes]]] = []
        self.states: list[Any] = []
        self.statuses: list[tuple[str, int]] = []
        self.ticks = 0
        self.running = False
        self.ran = False
        self._stop = threading.Event()
        self._thread: threading.Thread | None = None
        # Called on the connect's thread, while it waits.
        self.while_connecting: Any = None
        self.connect_cancelled = False
        self._strings: list[Any] = []

    def _fail(self, error_out: Any, status: int, message: str) -> int:
        buf = ctypes.create_string_buffer(message.encode())
        self._strings.append(buf)
        error_out._obj.value = ctypes.addressof(buf)
        return status

    def _string_out(self, out: Any, value: Any) -> None:
        buf = ctypes.create_string_buffer(json.dumps(value).encode())
        self._strings.append(buf)
        out._obj.value = ctypes.addressof(buf)

    def reactor_robot_free_string(self, ptr: Any) -> None:
        pass

    # -- connect ------------------------------------------------------------

    def reactor_robot_connect(self, config_json: bytes, connect_out: Any, error_out: Any) -> int:
        self.configs.append(json.loads(config_json))
        connect_out._obj.value = 7
        return _ffi.ROBOT_OK

    def reactor_robot_connect_wait(self, connect, timeout_ms, robot_out, error_out) -> int:
        if self.while_connecting is not None:
            self.while_connecting()
        if self.connect_cancelled:
            return self._fail(error_out, _ffi.ROBOT_CANCELLED, "the connect was cancelled")
        config = self.configs[-1]
        published = config["cameras"] or MODEL_CAMERAS
        for camera in config["readers"]:
            if camera not in MODEL_CAMERAS:
                return self._fail(
                    error_out,
                    _ffi.ROBOT_UNKNOWN_CAMERA,
                    f'the model has no camera "{camera}"; its cameras are '
                    + json.dumps(MODEL_CAMERAS, separators=(", ", ":")),
                )
            if camera not in published:
                return self._fail(
                    error_out,
                    _ffi.ROBOT_UNKNOWN_CAMERA,
                    f'camera "{camera}" has a reader, but the robot does not publish it',
                )
        self.sets.extend([config["set"]] if config["set"] else [])
        robot_out._obj.value = 42
        return _ffi.ROBOT_OK

    def reactor_robot_connect_cancel(self, connect: Any) -> None:
        self.connect_cancelled = True

    def reactor_robot_connect_free(self, connect: Any) -> None:
        pass

    def reactor_robot_on_actions(self, robot, callback, user_data) -> int:
        self.actions_callback = callback
        return _ffi.ROBOT_OK

    def reactor_robot_on_hold(self, robot, callback, user_data) -> int:
        return _ffi.ROBOT_OK

    def reactor_robot_on_connection(self, robot, callback, user_data) -> int:
        return _ffi.ROBOT_OK

    def reactor_robot_destroy(self, robot: Any) -> int:
        self.reactor_robot_stop(robot)
        thread = self._thread
        if thread is not None and thread is not threading.current_thread():
            thread.join()
        self.destroyed.append(_value(robot))
        return self.destroy_status

    # -- registration --------------------------------------------------------

    def reactor_robot_camera(self, robot, name, callback, user_data, error_out) -> int:
        assert _value(robot) == 42
        self.cameras[name.decode()] = callback
        return _ffi.ROBOT_OK

    def reactor_robot_state(self, robot, callback, user_data, error_out) -> int:
        assert _value(robot) == 42
        self.state = callback
        return _ffi.ROBOT_OK

    def reactor_robot_set(self, robot, fields_json, error_out) -> int:
        assert _value(robot) == 42
        if self.set_status != _ffi.ROBOT_OK:
            return self._fail(error_out, self.set_status, "role robot may not send set_color")
        self.sets.append(json.loads(fields_json))
        return _ffi.ROBOT_OK

    def reactor_robot_set_begin(self, robot, fields_json, set_out, error_out) -> int:
        assert _value(robot) == 42
        op: dict[str, Any] = {
            "fields": json.loads(fields_json),
            "done": threading.Event(),
            "status": self.set_status,
            "cancelled": False,
            "freed": False,
        }
        op_id = len(self.set_ops) + 1
        self.set_ops[op_id] = op
        if op["status"] == _ffi.ROBOT_OK:
            self.sets.append(op["fields"])
        if self.hold_next_set:
            self.hold_next_set = False
        else:
            op["done"].set()
        set_out._obj.value = op_id
        self.set_begun.set()
        return _ffi.ROBOT_OK

    def release_set(self) -> None:
        """Answer every set whose answer is held."""
        for op in self.set_ops.values():
            op["done"].set()

    def reactor_robot_set_wait(self, set_, timeout_ms, error_out) -> int:
        op = self.set_ops[_value(set_)]
        timeout = _value(timeout_ms)
        op["done"].wait(None if timeout < 0 else timeout / 1000)
        if not op["done"].is_set():
            return self._fail(error_out, _ffi.ROBOT_PENDING, "the set is still on its way")
        if op["cancelled"]:
            return self._fail(error_out, _ffi.ROBOT_CANCELLED, "cancelled")
        if op["status"] != _ffi.ROBOT_OK:
            return self._fail(error_out, op["status"], "role robot may not send set_color")
        return _ffi.ROBOT_OK

    def reactor_robot_set_cancel(self, set_) -> None:
        op = self.set_ops[_value(set_)]
        if not op["done"].is_set():
            op["cancelled"] = True
            op["done"].set()

    def reactor_robot_set_free(self, set_) -> None:
        self.set_ops[_value(set_)]["freed"] = True

    # -- the run -------------------------------------------------------------

    def read_once(self) -> None:
        """One tick: every reader, as the library calls and copies them."""
        frames: dict[str, tuple[int, int, bytes]] = {}
        for name, callback in self.cameras.items():
            frame = _ffi.ReactorRobotFrame()
            status = callback(ctypes.pointer(frame), None)
            self.statuses.append((name, status))
            if status == 1:
                frames[name] = (
                    frame.width,
                    frame.height,
                    ctypes.string_at(frame.data, frame.len),
                )
        self.frames.append(frames)
        if self.state is not None:
            out = ctypes.c_void_p()
            status = self.state(ctypes.pointer(out), None)
            self.statuses.append(("state", status))
            if status == 1:
                self.states.append(json.loads(ctypes.string_at(out.value)))
        self.ticks += 1

    def reactor_robot_start(self, robot, hz, error_out) -> int:
        if self.start_status != _ffi.ROBOT_OK:
            return self._fail(error_out, self.start_status, "the robot did not publish elbow")
        if self.running:
            return self._fail(error_out, _ffi.ROBOT_INVALID_ARGUMENT, "the robot already runs")
        self.started_hz.append(_value(hz))
        self._stop.clear()
        self.running = self.ran = True

        def tick() -> None:
            while not self._stop.wait(0.005):
                self.read_once()
                self.deliver(self.ticks)
            self.running = False

        self._thread = threading.Thread(target=tick, name="fake-robot-tick")
        self._thread.start()
        return _ffi.ROBOT_OK

    def reactor_robot_stop(self, robot: Any) -> int:
        # As the library does: asks the run to stop, without waiting for it.
        self._stop.set()
        return _ffi.ROBOT_OK

    def reactor_robot_run_wait(self, robot, timeout_ms, error_out) -> int:
        thread = self._thread
        if thread is not None:
            timeout = _value(timeout_ms)
            thread.join(None if timeout < 0 else timeout / 1000)
            if thread.is_alive():
                return self._fail(error_out, _ffi.ROBOT_PENDING, "the run is still running")
        return _ffi.ROBOT_OK

    def reactor_robot_run_stats(self, robot, out, error_out) -> int:
        if not self.ran:
            self._string_out(out, None)
            return _ffi.ROBOT_OK
        readers = [
            {
                "kind": "camera",
                "name": name,
                "read": self.ticks,
                "empty": 0,
                "late": 0,
                "busy": 0,
                "failed": 0,
            }
            for name in self.cameras
        ]
        self._string_out(
            out,
            {
                "running": self.running,
                "hz": self.started_hz[-1],
                "ticks": self.ticks,
                "missed_ticks": 0,
                "sent": self.ticks,
                "send_errors": 0,
                "empty_ticks": 0,
                "readers": readers,
            },
        )
        return _ffi.ROBOT_OK

    def deliver(self, step: int) -> None:
        values = (ctypes.c_double * 1)(float(step))
        raw = _ffi.ReactorRobotActions(
            step=step,
            capture_time_us=1_000 + step,
            chunk=values,
            rows=1,
            columns=1,
            dt_ms=20.0,
            names=None,
            extra_json=b"{}",
            generate_ms=1.0,
            observation_age_ms=2.0,
            episode_id=0,
        )
        if self.actions_callback is not None:
            self.actions_callback(ctypes.pointer(raw), None)


@pytest.fixture
def lib(monkeypatch: pytest.MonkeyPatch) -> FakeRobotLib:
    fake = FakeRobotLib()

    def unused(*_args: Any) -> int:
        raise AssertionError("not part of the registration")

    # The binding refuses a library without the whole robot ABI.
    for name in _ffi.ROBOT_FUNCTIONS:
        if not hasattr(fake, name):
            setattr(fake, name, unused)
    monkeypatch.setattr(_ffi, "get_robot_lib", lambda: fake)
    return fake


def _robot(**kwargs: Any) -> Robot:
    return Robot("robot-echo", local=True, api_url="http://localhost:8080", **kwargs)


def _image(value: int, height: int = 2, width: int = 3) -> np.ndarray:
    return np.full((height, width, 3), value, dtype=np.uint8)


def _eventually(condition: Any, timeout: float = 5.0) -> None:
    deadline = time.monotonic() + timeout
    while not condition():
        assert time.monotonic() < deadline, "timed out"
        time.sleep(0.005)


class TestRegistration:
    def test_a_call_and_a_decorator_register_the_same_and_return_the_function(
        self, lib: FakeRobotLib
    ) -> None:
        robot = _robot()

        def scene() -> np.ndarray:
            return _image(1)

        assert robot.camera("scene", scene) is scene

        @robot.camera("wrist")
        def wrist() -> np.ndarray:
            return _image(2)

        @robot.state
        def state() -> dict[str, Any]:
            return {"q": [0.5]}

        @robot.on_actions
        def act(actions: Actions) -> None:
            pass

        assert callable(wrist) and wrist().shape == (2, 3, 3)
        assert state() == {"q": [0.5]}
        assert callable(act)

        robot.connect().result(5)
        try:
            assert lib.configs[-1]["readers"] == ["scene", "wrist"]
            assert set(lib.cameras) == {"scene", "wrist"}
            assert lib.state is not None
        finally:
            robot.close()

    def test_the_decorator_forms_with_parentheses(self, lib: FakeRobotLib) -> None:
        robot = _robot()

        @robot.state()
        def state() -> dict[str, Any]:
            return {"q": [0.5]}

        @robot.on_actions(loop=None)
        def act(actions: Actions) -> None:
            pass

        assert state() == {"q": [0.5]} and callable(act)

    def test_the_one_call_form_registers_everything(self, lib: FakeRobotLib) -> None:
        seen: list[Actions] = []
        robot = _robot(
            hz=30,
            cameras={"scene": lambda: _image(1)},
            state=lambda: {"q": [0.5]},
            on_actions=seen.append,
        )
        robot.connect().result(5)
        try:
            config = lib.configs[-1]
            # The cameras given readers are the ones published.
            assert config["cameras"] == ["scene"]
            assert config["readers"] == ["scene"]
            robot.start()
            assert lib.started_hz == [30.0]
            robot.dispatch(timeout=5)
            assert seen, "the actions callback was set"
        finally:
            robot.close()

    def test_a_name_or_reader_that_cannot_be_one_is_refused(self, lib: FakeRobotLib) -> None:
        robot = _robot()
        with pytest.raises(ValueError, match="needs a name"):
            robot.camera("", lambda: None)
        with pytest.raises(TypeError, match="callable"):
            robot.camera("scene", 42)  # type: ignore[arg-type]
        with pytest.raises(TypeError, match="callable"):
            robot.state(42)  # type: ignore[arg-type]
        with pytest.raises(TypeError, match="callable"):
            robot.on_actions(42)
        with pytest.raises(TypeError, match="callable"):
            _robot(cameras={"scene": 42})  # type: ignore[dict-item]
        for hz in (0, -1, float("nan"), float("inf")):
            with pytest.raises(InvalidArgumentError, match="hz"):
                _robot(hz=hz)
        assert lib.configs == [], "nothing went over the network"

    def test_an_unknown_camera_fails_the_connect_with_a_clear_message(
        self, lib: FakeRobotLib
    ) -> None:
        robot = _robot()
        robot.camera("elbow", lambda: _image(1))

        with pytest.raises(UnknownCameraError) as raised:
            robot.connect().result(5)
        assert str(raised.value) == (
            'the model has no camera "elbow"; its cameras are ["scene", "wrist"]'
        )
        assert lib.destroyed == [] and robot.session_id is None

    def test_a_camera_the_robot_does_not_publish_fails_the_connect(self, lib: FakeRobotLib) -> None:
        robot = _robot(cameras=["scene"])
        robot.camera("wrist", lambda: _image(1))
        with pytest.raises(UnknownCameraError, match="does not publish it"):
            robot.connect().result(5)

    def test_a_reader_registered_once_connected_is_handed_over_at_once(
        self, lib: FakeRobotLib
    ) -> None:
        robot = _robot().connect().result(5)
        try:
            assert lib.cameras == {}
            robot.camera("scene", lambda: _image(1))
            robot.state(lambda: {"q": [1]})
            assert list(lib.cameras) == ["scene"] and lib.state is not None
            # Replaced: the library gets the new one, and keeps the old alive.
            robot.camera("scene", lambda: _image(2))
            assert len(robot._native_readers) == 3
        finally:
            robot.close()
        assert robot._native_readers == []


class TestReaders:
    def test_a_frame_and_a_state_reach_the_library_copied(self, lib: FakeRobotLib) -> None:
        pixels = _image(7, height=2, width=4)
        # Read-only, as a frame a driver hands out may be.
        frozen = _image(9)
        frozen.setflags(write=False)
        robot = _robot(
            cameras={"scene": lambda: pixels, "wrist": lambda: frozen},
            state=lambda: {"q": [0.25]},
        )
        robot.connect().result(5)
        try:
            lib.read_once()
            assert lib.frames[-1]["scene"] == (4, 2, pixels.tobytes())
            assert lib.frames[-1]["wrist"] == (3, 2, _image(9).tobytes())
            assert lib.states[-1] == {"q": [0.25]}
        finally:
            robot.close()

    def test_none_is_no_frame_and_a_reader_that_raises_is_logged(
        self, lib: FakeRobotLib, caplog: pytest.LogCaptureFixture
    ) -> None:
        def broken() -> np.ndarray:
            raise OSError("the camera is gone")

        robot = (
            _robot(cameras={"scene": lambda: None, "wrist": broken}, state=lambda: None)
            .connect()
            .result(5)
        )
        try:
            lib.read_once()
            assert dict(lib.statuses) == {"scene": 0, "wrist": -1, "state": 0}
            assert lib.frames[-1] == {}
            assert "the reader of camera 'wrist' failed" in caplog.text
        finally:
            robot.close()

    def test_a_frame_without_a_shape_or_a_state_not_json_fails_the_read(
        self, lib: FakeRobotLib
    ) -> None:
        robot = (
            _robot(cameras={"scene": lambda: b"\x00" * 12}, state=lambda: {"when": object()})
            .connect()
            .result(5)
        )
        try:
            lib.read_once()
            assert dict(lib.statuses) == {"scene": -1, "state": -1}
        finally:
            robot.close()

    def test_a_wedged_close_keeps_the_readers_alive(self, lib: FakeRobotLib) -> None:
        lib.destroy_status = -1
        robot = _robot(cameras={"scene": lambda: _image(1)}).connect().result(5)
        reader = robot._native_readers[0]
        robot.close()
        assert reader in robot_module._WEDGED


class TestSet:
    def test_fields_set_before_connect_go_with_it(self, lib: FakeRobotLib) -> None:
        robot = _robot()
        assert robot.set(task_description="pick the cube", speed=0.5).result(1) is None
        assert lib.configs == [], "nothing is sent before connect"
        robot.set(speed=1.0)
        assert robot.fields == {"task_description": "pick the cube", "speed": 1.0}

        robot.connect().result(5)
        try:
            assert lib.configs[-1]["set"] == {"task_description": "pick the cube", "speed": 1.0}
        finally:
            robot.close()
        # And at every connect.
        robot.connect().result(5)
        robot.close()
        assert lib.configs[-1]["set"] == {"task_description": "pick the cube", "speed": 1.0}

    def test_fields_set_while_connected_are_sent_now(self, lib: FakeRobotLib) -> None:
        robot = _robot().connect().result(5)
        try:
            robot.set(task_description="place it").result(5)
            assert lib.sets == [{"task_description": "place it"}]
            lib.set_status = _ffi.ROBOT_CORE_ERROR
            with pytest.raises(RobotError, match="set_color"):
                robot.set(color="red").result(5)
            assert robot.fields["color"] == "red", "kept for the next connect"
        finally:
            robot.close()

    def test_concurrent_sets_reach_the_model_in_the_order_they_were_recorded(
        self, lib: FakeRobotLib
    ) -> None:
        robot = _robot().connect().result(5)
        try:
            # The first answer is held, so every other set queues behind it.
            lib.hold_next_set = True
            first = robot.set(speed=-1)
            assert lib.set_begun.wait(5)
            start = threading.Barrier(8)
            futures: list[Any] = []

            def set_one(n: int) -> None:
                start.wait(5)
                futures.append(robot.set(speed=n))

            threads = [threading.Thread(target=set_one, args=(n,)) for n in range(8)]
            for thread in threads:
                thread.start()
            for thread in threads:
                thread.join(5)
            lib.release_set()
            for future in [first, *futures]:
                assert future.result(5) is None
            assert lib.sets[0] == {"speed": -1}
            assert sorted(s["speed"] for s in lib.sets[1:]) == list(range(8))
            assert lib.sets[-1] == {"speed": robot.fields["speed"]}, (
                "the model ends with the value the robot keeps"
            )
        finally:
            robot.close()

    def test_cancelling_a_set_cancels_the_native_set(self, lib: FakeRobotLib) -> None:
        robot = _robot().connect().result(5)
        try:
            lib.hold_next_set = True
            cancelled = robot.set(task_description="pick", speed=1)
            assert lib.set_begun.wait(5)
            assert cancelled.cancel()
            with pytest.raises(concurrent.futures.CancelledError):
                cancelled.result(5)
            next_set = robot.set(speed=2)
            assert next_set.result(5) is None
            op = lib.set_ops[1]
            assert op["cancelled"] and op["freed"], op
            assert lib.sets[-1] == {"speed": 2}
            assert robot.fields == {"task_description": "pick", "speed": 2}
        finally:
            robot.close()

    def test_close_ends_the_set_thread_and_settles_every_set_queued(
        self, lib: FakeRobotLib
    ) -> None:
        robot = _robot().connect().result(5)
        robot.set(speed=1).result(5)
        worker = robot._set_worker
        assert worker is not None and worker.is_alive()
        robot.close()
        assert not worker.is_alive(), "close ends the set thread"

        robot.connect().result(5)
        lib.hold_next_set = True
        in_flight = robot.set(speed=2)
        assert lib.set_begun.wait(5)
        queued = [robot.set(speed=n) for n in (3, 4)]
        worker = robot._set_worker
        robot.close()
        assert worker is not None and not worker.is_alive()
        for future in [in_flight, *queued]:
            assert future.done()
            assert future.result(0) is None, "settled as a set while not connected"
        assert robot.fields["speed"] == 4, "kept for the next connect"

    def test_a_field_set_while_connecting_is_not_lost(self, lib: FakeRobotLib) -> None:
        robot = _robot()
        robot.set(task_description="pick")
        lib.while_connecting = lambda: robot.set(task_description="place", speed=2)
        robot.connect().result(5)
        try:
            assert lib.sets == [
                {"task_description": "pick"},
                {"task_description": "place", "speed": 2},
            ]
        finally:
            robot.close()

    def test_a_value_that_is_not_json_is_refused_and_not_kept(self, lib: FakeRobotLib) -> None:
        robot = _robot()
        with pytest.raises(TypeError):
            robot.set(when=object())
        assert robot.fields == {}


class TestRun:
    def test_run_connects_ticks_until_stopped_and_closes(self, lib: FakeRobotLib) -> None:
        seen: list[Actions] = []
        runner = threading.current_thread()
        threads: set[threading.Thread] = set()
        robot: Robot

        def act(actions: Actions) -> None:
            threads.add(threading.current_thread())
            seen.append(actions)
            if len(seen) == 5:
                robot.stop()

        robot = _robot(
            hz=50,
            cameras={"scene": lambda: _image(3)},
            state=lambda: {"q": [0.5]},
            on_actions=act,
        )
        stats = robot.run()

        assert isinstance(stats, RunStats)
        assert not stats.running and stats.hz == 50.0 and stats.ticks >= 5
        assert stats.readers[0] == ReaderStats(
            kind="camera", name="scene", read=stats.ticks, empty=0, late=0, busy=0, failed=0
        )
        assert len(seen) >= 5
        assert threads == {runner}, "the actions callback ran on the thread that runs"
        assert lib.frames and lib.states
        assert lib.destroyed == [42], "run() closed what it connected"
        assert robot.session_id is None

    def test_ctrl_c_stops_the_run_and_is_raised_again(self, lib: FakeRobotLib) -> None:
        def interrupt(actions: Actions) -> None:
            raise KeyboardInterrupt

        robot = _robot(hz=50, cameras={"scene": lambda: _image(3)}, on_actions=interrupt)
        with pytest.raises(KeyboardInterrupt):
            robot.run()
        assert not lib.running
        assert lib.destroyed == [42]

    def test_run_returns_only_once_the_loop_left_its_last_tick(self, lib: FakeRobotLib) -> None:
        entered = threading.Event()
        release = threading.Event()
        hold = threading.Event()

        def scene() -> Any:
            if hold.is_set():
                entered.set()
                release.wait(5)
            return _image(3)

        robot = _robot(hz=50, cameras={"scene": scene}).connect().result(5)
        returned: list[Any] = []
        runner = threading.Thread(target=lambda: returned.append(robot.run()))
        try:
            runner.start()
            while lib.ticks < 2:
                time.sleep(0.005)
            hold.set()
            assert entered.wait(5)
            robot.stop()
            runner.join(0.2)
            assert runner.is_alive(), "run() returned while the last read was in flight"

            release.set()
            runner.join(5)
            assert not runner.is_alive()
            (stats,) = returned
            assert stats is not None and not stats.running
            assert stats.ticks == lib.ticks, "the final counters, the held tick's included"
        finally:
            release.set()
            robot.close()

    def test_ctrl_c_while_connecting_cancels_the_connect(
        self, lib: FakeRobotLib, monkeypatch: pytest.MonkeyPatch
    ) -> None:
        entered = threading.Event()
        release = threading.Event()

        def connecting() -> None:
            entered.set()
            release.wait(5)

        lib.while_connecting = connecting
        robot = _robot(hz=50, cameras={"scene": lambda: _image(3)})
        connects: list[Any] = []
        connect = robot.connect

        def interrupted() -> Any:
            future = connect()
            connects.append(future)

            def result(timeout: float | None = None) -> Any:
                assert entered.wait(5)
                raise KeyboardInterrupt  # Ctrl-C while the native connect waits

            future.result = result
            return future

        monkeypatch.setattr(robot, "connect", interrupted)
        with pytest.raises(KeyboardInterrupt):
            robot.run()
        assert lib.connect_cancelled, "the native connect was cancelled"

        release.set()
        (future,) = connects
        deadline = time.monotonic() + 5
        while not future.done():
            assert time.monotonic() < deadline
            time.sleep(0.005)
        assert future.cancelled()
        assert robot._handle is None, "no robot attaches after run() is gone"
        assert lib.destroyed == []

    def test_run_on_a_connected_robot_leaves_it_connected(self, lib: FakeRobotLib) -> None:
        robot = _robot(cameras={"scene": lambda: _image(3)}).connect().result(5)
        try:
            assert robot.run_stats is None, "nothing ran yet"
            threading.Timer(0.1, robot.stop).start()
            stats = robot.run(hz=20)
            assert stats is not None and not stats.running
            assert lib.started_hz == [20.0]
            assert lib.destroyed == []
        finally:
            robot.close()
        assert robot.run_stats is None

    def test_start_reports_what_the_library_refused(self, lib: FakeRobotLib) -> None:
        robot = _robot(cameras={"scene": lambda: _image(3)})
        with pytest.raises(RuntimeError, match="not connected"):
            robot.start(10)
        robot.connect().result(5)
        try:
            with pytest.raises(InvalidArgumentError, match="hz"):
                robot.start(0)
            robot.start()
            assert lib.started_hz == [0.0], "0 asks for the model's rate"
            with pytest.raises(InvalidArgumentError, match="already runs"):
                robot.start()
            robot.stop()
            lib.start_status = _ffi.ROBOT_UNKNOWN_CAMERA
            with pytest.raises(UnknownCameraError, match="elbow"):
                robot.start()
            lib.start_status = _ffi.ROBOT_NOT_CONNECTED
            with pytest.raises(NotConnectedError):
                robot.start()
        finally:
            robot.close()
        robot.stop()  # closed: nothing to stop
