"""`reactor_robot` against a faked `libreactor_ffi`.

The fake implements the robot's C ABI over plain Python data: it copies frames
and state as the library does, and delivers actions from a thread of its own
through the real ctypes callback and `ReactorRobotActions` struct, so what the
binding reads out of them is what it would read from the library.

The tests at the end run against the real library and skip without a build.
"""

from __future__ import annotations

import asyncio
import concurrent.futures
import ctypes
import json
import threading
import time
from pathlib import Path
from typing import Any

import numpy as np
import pytest

import reactor_robot
from reactor_robot import (
    ActionRow,
    Actions,
    ConnectionEvent,
    Hold,
    InvalidArgumentError,
    NotConnectedError,
    Robot,
    RobotError,
    RobotFuture,
    UnknownCameraError,
)
from reactor_sdk import LOCAL_API_URL, _ffi


def _value(arg: Any) -> Any:
    """What a ctypes scalar argument holds, as the library would read it."""
    return arg.value if hasattr(arg, "value") else arg


class FakeRobotLib:
    """The robot half of the C ABI, plus `reactor_free_string`."""

    def __init__(self) -> None:
        self.connect_config: dict[str, Any] | None = None
        self.config_status = _ffi.ROBOT_OK
        self.connect_status = _ffi.ROBOT_OK
        # While set and not released, a connect keeps trying, as one against a
        # session that never gets ready does.
        self.connect_gate: threading.Event | None = None
        self.connect_cancelled = threading.Event()
        self.connect_threads: list[threading.Thread] = []
        self.freed_connects: list[int] = []
        self.send_status = _ffi.ROBOT_OK
        self.error_message = b""
        self.now = 1_000
        self.captures: dict[int, dict[str, Any]] = {}
        self.sent: list[dict[str, Any]] = []
        self.freed_captures: list[int] = []
        self.freed_strings: list[int] = []
        self.destroyed: list[int] = []
        self.destroy_status = 0
        self.callback: Any = None
        self.execute_callback: Any = None
        self.execute_calls = 0
        self.hold_callback: Any = None
        self.connection_callback: Any = None
        self.session_id: bytes | None = b"sess_1"
        self.media = (0, 0)
        self.episode_status = _ffi.ROBOT_OK
        self.episodes_started = 0
        self.running_episode: int | None = None
        self.episode_calls: list[tuple[str, Any]] = []
        self.run_status = _ffi.ROBOT_OK
        self.runs: dict[int, tuple[int, int]] = {}
        self.freed_runs: list[int] = []
        self.on_wait: Any = None
        self.results_status = _ffi.ROBOT_OK
        self.recorded: list[tuple[int, str]] = []
        self._next = 100
        self._strings: list[Any] = []

    # -- errors ------------------------------------------------------------

    def _fail(self, error_out: Any, status: int) -> int:
        buf = ctypes.create_string_buffer(self.error_message)
        self._strings.append(buf)
        error_out._obj.value = ctypes.addressof(buf)
        return status

    def reactor_free_string(self, ptr: Any) -> None:
        self.freed_strings.append(_value(ptr))

    # -- robot -------------------------------------------------------------

    def reactor_robot_connect(self, config_json: bytes, connect_out: Any, error_out: Any) -> int:
        self.connect_config = json.loads(config_json)
        self.connect_threads.append(threading.current_thread())
        if self.config_status != _ffi.ROBOT_OK:
            return self._fail(error_out, self.config_status)
        connect_out._obj.value = 7
        return _ffi.ROBOT_OK

    def reactor_robot_connect_wait(self, connect, timeout_ms, robot_out, error_out) -> int:
        assert _value(connect) == 7
        assert _value(timeout_ms) < 0, "the binding waits for as long as it takes"
        gate = self.connect_gate
        while gate is not None and not gate.is_set() and not self.connect_cancelled.is_set():
            gate.wait(0.01)
        if self.connect_cancelled.is_set():
            return self._fail(error_out, _ffi.ROBOT_CANCELLED)
        if self.connect_status != _ffi.ROBOT_OK:
            return self._fail(error_out, self.connect_status)
        robot_out._obj.value = 42
        return _ffi.ROBOT_OK

    def reactor_robot_connect_cancel(self, connect: Any) -> None:
        assert _value(connect) == 7
        self.connect_cancelled.set()

    def reactor_robot_connect_free(self, connect: Any) -> None:
        self.freed_connects.append(_value(connect))

    def reactor_robot_clock_now_us(self) -> int:
        self.now += 10
        return self.now

    def reactor_robot_capture_begin(self, robot: Any) -> int:
        assert _value(robot) == 42
        self._next += 1
        self.captures[self._next] = {"stamp": self.reactor_robot_clock_now_us(), "frames": {}}
        return self._next

    def reactor_capture_time_us(self, capture: Any) -> int:
        return self.captures[_value(capture)]["stamp"]

    def reactor_capture_frame(
        self, capture, track, fmt, width, height, data, size, stamp, error_out
    ) -> int:
        cap = self.captures[_value(capture)]
        w, h, n = _value(width), _value(height), _value(size)
        if _value(fmt) != _ffi.PIXEL_FORMAT_RGB8 or n != w * h * 3 or track in cap["frames"]:
            return self._fail(error_out, _ffi.ROBOT_INVALID_ARGUMENT)
        # Copied now, as the library does, so the caller may reuse its buffer.
        pixels = ctypes.string_at(data, n) if not isinstance(data, bytes) else data[:n]
        at = stamp._obj.value if stamp is not None else cap["stamp"]
        cap["frames"][track.decode()] = (w, h, pixels, at)
        return _ffi.ROBOT_OK

    def reactor_capture_state_json(self, capture, state_json, error_out) -> int:
        state = json.loads(state_json)
        if not isinstance(state, dict):
            return self._fail(error_out, _ffi.ROBOT_INVALID_ARGUMENT)
        self.captures[_value(capture)]["state"] = state
        return _ffi.ROBOT_OK

    def reactor_capture_free(self, capture: Any) -> None:
        ptr = _value(capture)
        self.freed_captures.append(ptr)
        del self.captures[ptr]

    def reactor_robot_send(self, robot, capture, error_out) -> int:
        cap = self.captures.pop(_value(capture))
        if self.send_status != _ffi.ROBOT_OK:
            return self._fail(error_out, self.send_status)
        self.sent.append(cap)
        return _ffi.ROBOT_OK

    def reactor_robot_send_pending(self, robot, capture, on_done, user_data, error_out) -> int:
        # The outcome of each capture is the send-observation suite's; here a
        # send is only a send.
        return self.reactor_robot_send(robot, capture, error_out)

    def reactor_robot_on_actions(self, robot, callback, user_data) -> int:
        self.callback = callback
        return _ffi.ROBOT_OK

    def reactor_robot_execute(self, robot, callback, user_data) -> int:
        assert _value(robot) == 42 and callback is not None
        self.execute_callback = callback
        self.execute_calls += 1
        return _ffi.ROBOT_OK

    def reactor_robot_on_hold(self, robot, callback, user_data) -> int:
        self.hold_callback = callback
        return _ffi.ROBOT_OK

    def reactor_robot_on_connection(self, robot, callback, user_data) -> int:
        self.connection_callback = callback
        return _ffi.ROBOT_OK

    def reactor_robot_destroy(self, robot: Any) -> int:
        self.destroyed.append(_value(robot))
        return self.destroy_status

    def reactor_robot_session_id(self, robot: Any) -> int | None:
        assert _value(robot) == 42
        if self.session_id is None:
            return None
        buf = ctypes.create_string_buffer(self.session_id)
        self._strings.append(buf)
        return ctypes.addressof(buf)

    def reactor_robot_media_received(self, robot: Any, video_out: Any, audio_out: Any) -> int:
        assert _value(robot) == 42
        video_out._obj.value, audio_out._obj.value = self.media
        return _ffi.ROBOT_OK

    def reactor_robot_start_episode(self, robot, start_json, episode_id_out, error_out) -> int:
        assert _value(robot) == 42
        start = json.loads(start_json) if start_json is not None else None
        self.episode_calls.append(("start", start))
        if self.episode_status != _ffi.ROBOT_OK:
            return self._fail(error_out, self.episode_status)
        self.episodes_started += 1
        self.running_episode = self.episodes_started
        episode_id_out._obj.value = self.episodes_started
        return _ffi.ROBOT_OK

    def reactor_robot_end_episode(self, robot, episode_id, aborted, ended_out, error_out) -> int:
        assert _value(robot) == 42
        episode_id, aborted = _value(episode_id), _value(aborted)
        self.episode_calls.append(("end", (episode_id, aborted)))
        if self.episode_status != _ffi.ROBOT_OK:
            return self._fail(error_out, self.episode_status)
        ended = self.running_episode == episode_id
        if ended:
            self.running_episode = None
        ended_out._obj.value = int(ended)
        return _ffi.ROBOT_OK

    def reactor_robot_episode_run(self, robot, episode_id, max_steps) -> int:
        assert _value(robot) == 42
        self._next += 1
        self.runs[self._next] = (_value(episode_id), _value(max_steps))
        return self._next

    def reactor_episode_run_wait(self, run, result_out, error_out) -> int:
        episode_id, max_steps = self.runs[_value(run)]
        self.episode_calls.append(("run", (episode_id, max_steps)))
        if self.on_wait is not None:
            self.on_wait()
        if self.run_status != _ffi.ROBOT_OK:
            return self._fail(error_out, self.run_status)
        # The robot ends it on its last step when it has a limit; otherwise
        # an operator declares it a success.
        reached = max_steps >= 0
        if self.running_episode == episode_id:
            self.running_episode = None
        result = {
            "episode_id": episode_id,
            "result": "aborted" if reached else "success",
            "steps": max_steps if reached else 7,
            "duration_ms": 125.5,
            "reached_max_steps": reached,
        }
        buf = ctypes.create_string_buffer(json.dumps(result).encode())
        self._strings.append(buf)
        result_out._obj.value = ctypes.addressof(buf)
        return _ffi.ROBOT_OK

    def reactor_episode_run_free(self, run: Any) -> None:
        self.freed_runs.append(_value(run))
        del self.runs[_value(run)]

    # -- step results --------------------------------------------------------

    def _json_out(self, out: Any, value: Any) -> None:
        buf = ctypes.create_string_buffer(json.dumps(value).encode())
        self._strings.append(buf)
        out._obj.value = ctypes.addressof(buf)

    def reactor_robot_episode_steps(self, robot, episode_id, steps_out, error_out) -> int:
        assert _value(robot) == 42
        if self.results_status != _ffi.ROBOT_OK:
            return self._fail(error_out, self.results_status)
        step = {
            "number": 5,
            "step": 4,
            "capture_time_us": 1_000_200,
            "episode_id": _value(episode_id),
            "episode_step": 1,
            "sent": True,
            "chunk": [[0.5, 1.5]],
            "dt_ms": 20.0,
            "names": ["j0", "j1"],
            "extra": {},
            "generate_ms": 4.0,
            "observation_age_ms": 6.0,
            "capture_to_action_ms": None,
            "task": "pick the cube",
            "skew_us": {"scene": 0},
            "repeated": [],
            "missing": [],
            "future_field": 1,
            "files": [{"name": "step.json", "content_type": "application/json", "size": 300}],
        }
        self._json_out(steps_out, [step])
        return _ffi.ROBOT_OK

    def reactor_robot_episode_record(self, robot, episode_id, path, out, error_out) -> int:
        assert _value(robot) == 42
        if self.results_status != _ffi.ROBOT_OK:
            return self._fail(error_out, self.results_status)
        self.recorded.append((_value(episode_id), path.decode()))
        recording = {
            "path": path.decode(),
            "session_id": "sess_1",
            "episode": {"episode_id": _value(episode_id), "result": "success"},
            "cameras": ["scene"],
            "steps": [4, 5],
        }
        self._json_out(out, recording)
        return _ffi.ROBOT_OK

    # -- the run, which tests/test_robot_registration.py covers ---------------

    def reactor_robot_camera(self, robot, name, callback, user_data, error_out) -> int:
        raise AssertionError("no reader is registered here")

    def reactor_robot_state(self, robot, callback, user_data, error_out) -> int:
        raise AssertionError("no reader is registered here")

    def reactor_robot_set(self, robot, fields_json, error_out) -> int:
        raise AssertionError("no field is set here")

    def reactor_robot_set_begin(self, robot, fields_json, set_out, error_out) -> int:
        raise AssertionError("no field is set here")

    def reactor_robot_set_wait(self, set_, timeout_ms, error_out) -> int:
        raise AssertionError("no field is set here")

    def reactor_robot_set_cancel(self, set_) -> None:
        raise AssertionError("no field is set here")

    def reactor_robot_set_free(self, set_) -> None:
        raise AssertionError("no field is set here")

    def reactor_robot_start(self, robot, hz, error_out) -> int:
        raise AssertionError("no run is started here")

    def reactor_robot_stop(self, robot) -> int:
        return _ffi.ROBOT_OK

    def reactor_robot_run_stats(self, robot, out, error_out) -> int:
        raise AssertionError("no run is read here")

    def reactor_robot_run_wait(self, robot, timeout_ms, error_out) -> int:
        raise AssertionError("no run is waited for here")

    # -- the policy ----------------------------------------------------------

    def deliver(
        self,
        step: int,
        stamp: int,
        chunk: list[list[float]],
        names: list[str] | None = None,
        extra: dict[str, Any] | None = None,
        episode_id: int = 0,
    ) -> None:
        """Hand one actions message to the callback, from another thread, and
        wait for the callback to return, as the library's thread does."""

        def run() -> None:
            rows, columns = len(chunk), len(chunk[0])
            values = (ctypes.c_double * (rows * columns))(*[v for row in chunk for v in row])
            raw_names = (ctypes.c_char_p * columns)(*[n.encode() for n in names]) if names else None
            raw = _ffi.ReactorRobotActions(
                step=step,
                capture_time_us=stamp,
                chunk=values,
                rows=rows,
                columns=columns,
                dt_ms=20.0,
                names=raw_names,
                extra_json=json.dumps(extra or {}).encode(),
                generate_ms=3.5,
                observation_age_ms=7.25,
                episode_id=episode_id,
            )
            self.callback(ctypes.pointer(raw), None)

        thread = threading.Thread(target=run, name="fake-sdk-thread")
        thread.start()
        thread.join()

    def _on_thread(self, run: Any) -> None:
        thread = threading.Thread(target=run, name="fake-sdk-thread")
        thread.start()
        thread.join()

    def play(self, step: int, index: int, values: list[float], rows: int = 2) -> None:
        """Hand one row to the execute callback, from another thread."""

        def run() -> None:
            raw_values = (ctypes.c_double * len(values))(*values)
            raw = _ffi.ReactorRobotActionRow(
                step=step,
                index=index,
                rows=rows,
                values=raw_values,
                columns=len(values),
                due_us=5_000 + index * 20_000,
                capture_time_us=5_000,
                dt_ms=20.0,
                episode_id=0,
            )
            self.execute_callback(ctypes.pointer(raw), None)

        self._on_thread(run)

    def hold(self, reason: bytes, last_step: int, detail: bytes | None) -> None:
        """Hand one hold to the hold callback, from another thread."""

        def run() -> None:
            raw = _ffi.ReactorRobotHold(
                reason=reason, since_us=9_000, last_step=last_step, detail=detail
            )
            self.hold_callback(ctypes.pointer(raw), None)

        self._on_thread(run)

    def connection(
        self, state: bytes, attempt: int, session_id: bytes | None, detail: bytes | None
    ) -> None:
        """Hand one step of the connection to its callback, from another thread."""

        def run() -> None:
            raw = _ffi.ReactorRobotConnectionEvent(
                state=state, attempt=attempt, session_id=session_id, detail=detail
            )
            self.connection_callback(ctypes.pointer(raw), None)

        self._on_thread(run)


@pytest.fixture
def lib(monkeypatch: pytest.MonkeyPatch) -> FakeRobotLib:
    fake = FakeRobotLib()
    monkeypatch.setattr(_ffi, "get_lib", lambda: fake)
    return fake


@pytest.fixture
def robot(lib: FakeRobotLib) -> Robot:
    return Robot("robot-echo", local=True, api_url="http://localhost:8080").connect().result(5)


def _eventually(condition: Any, timeout: float = 5.0) -> None:
    deadline = time.monotonic() + timeout
    while not condition():
        assert time.monotonic() < deadline, "timed out"
        time.sleep(0.005)


# ── connect ────────────────────────────────────────────────────────────────


class TestConnect:
    def test_sends_the_configuration_as_the_library_reads_it(self, lib: FakeRobotLib) -> None:
        robot = Robot("robot-echo", jwt="tok", api_url="http://x", cameras=["scene"], local=False)
        assert lib.connect_config is None, "nothing goes over the network before connect()"

        assert robot.connect().result(5) is robot

        assert lib.connect_config == {
            "api_url": "http://x",
            "model": "robot-echo",
            "jwt": "tok",
            "local": False,
            "cameras": ["scene"],
            "mode": "streamed",
            "readers": [],
            "set": {},
            "action_timeout_ms": 1000,
            "reconnect": True,
        }
        assert lib.connect_threads[-1] is not threading.current_thread()
        assert lib.freed_connects == [7]
        assert robot.session_id == "sess_1"

    def test_local_without_an_api_url_targets_the_local_runtime(self, lib: FakeRobotLib) -> None:
        Robot("robot-echo", local=True).connect().result(5)

        assert lib.connect_config is not None
        assert lib.connect_config["api_url"] == LOCAL_API_URL

    def test_local_keeps_an_api_url_the_caller_chose(self, lib: FakeRobotLib) -> None:
        Robot("robot-echo", local=True, api_url="http://localhost:9000").connect().result(5)

        assert lib.connect_config is not None
        assert lib.connect_config["api_url"] == "http://localhost:9000"

    def test_a_stepped_robot_asks_the_library_for_stepped_mode(self, lib: FakeRobotLib) -> None:
        robot = Robot("robot-echo", local=True, mode="stepped")

        assert robot.connect().result(5) is robot

        assert lib.connect_config is not None
        assert lib.connect_config["mode"] == "stepped"

    def test_a_mode_that_is_neither_streamed_nor_stepped_is_refused(self) -> None:
        with pytest.raises(ValueError, match="mode must be"):
            Robot("robot-echo", local=True, mode="batched")  # type: ignore[arg-type]

    def test_the_api_key_is_exchanged_on_the_connect_thread(
        self, lib: FakeRobotLib, monkeypatch: pytest.MonkeyPatch
    ) -> None:
        exchanged: list[tuple[str, str, threading.Thread]] = []

        def fetch_jwt(api_key: str, api_url: str, models: list[str]) -> str:
            exchanged.append((api_key, models[0], threading.current_thread()))
            return "minted"

        monkeypatch.setattr(reactor_robot._robot, "fetch_jwt", fetch_jwt)
        robot = Robot("robot-echo", "key", api_url="http://x")
        assert exchanged == []

        robot.connect().result(5)

        assert exchanged[0][:2] == ("key", "robot-echo")
        assert exchanged[0][2] is not threading.current_thread()
        assert lib.connect_config is not None and lib.connect_config["jwt"] == "minted"

    def test_a_failed_connect_raises_from_result_with_the_library_message_and_frees_it(
        self, lib: FakeRobotLib
    ) -> None:
        lib.connect_status = _ffi.ROBOT_UNKNOWN_CAMERA
        lib.error_message = b"camera 'wrist' is not a video input"
        future = Robot("robot-echo", local=True, cameras=["wrist"]).connect()

        with pytest.raises(UnknownCameraError, match="wrist") as error:
            future.result(5)

        assert error.value.status == _ffi.ROBOT_UNKNOWN_CAMERA
        assert future.done() and not future.cancelled()
        assert lib.freed_strings == [ctypes.addressof(lib._strings[-1])]
        assert lib.freed_connects == [7]

    def test_a_refused_configuration_fails_the_future(self, lib: FakeRobotLib) -> None:
        lib.config_status = _ffi.ROBOT_INVALID_ARGUMENT
        lib.error_message = b"robot config is not valid"

        with pytest.raises(InvalidArgumentError, match="not valid"):
            Robot("robot-echo", local=True).connect().result(5)
        assert lib.freed_connects == []

    def test_a_library_without_the_robot_functions_is_refused(
        self, monkeypatch: pytest.MonkeyPatch
    ) -> None:
        monkeypatch.setattr(_ffi, "get_lib", lambda: object())

        with pytest.raises(RuntimeError, match="no robot functions"):
            Robot("robot-echo", local=True).connect()

    def test_result_times_out_while_the_connect_goes_on(self, lib: FakeRobotLib) -> None:
        lib.connect_gate = threading.Event()
        robot = Robot("robot-echo", local=True)
        future = robot.connect()

        with pytest.raises(TimeoutError):
            future.result(timeout=0.05)
        assert not future.done()
        assert robot.connect() is future, "a connect running is not started twice"

        lib.connect_gate.set()
        assert future.result(5) is robot
        assert future.done()
        assert robot.session_id == "sess_1"

    def test_cancel_stops_the_connect_in_the_library(self, lib: FakeRobotLib) -> None:
        lib.connect_gate = threading.Event()
        robot = Robot("robot-echo", local=True)
        future = robot.connect()
        _eventually(lambda: lib.connect_config is not None)

        assert future.cancel()

        with pytest.raises(concurrent.futures.CancelledError):
            future.result(5)
        assert future.done() and future.cancelled()
        assert not future.cancel(), "nothing left to cancel"
        assert lib.connect_cancelled.is_set()
        _eventually(lambda: lib.freed_connects == [7])
        assert robot.session_id is None
        assert lib.destroyed == []

    def test_a_connect_that_is_no_longer_the_robots_releases_only_its_own_robot(
        self, lib: FakeRobotLib
    ) -> None:
        robot = Robot("robot-echo", local=True)
        robot.connect().result(5)
        kept = robot._handle
        stale: RobotFuture[Robot] = RobotFuture()

        assert robot._attach(lib, 99, stale, {}) == (False, None)

        assert lib.destroyed == [99]
        assert robot._handle == kept
        robot.close()

    def test_a_cancel_before_the_library_started_still_reaches_it(self, lib: FakeRobotLib) -> None:
        lib.connect_gate = threading.Event()
        started = threading.Event()
        connect = lib.reactor_robot_connect

        def slow_connect(*args: Any) -> int:
            started.wait(5)
            return connect(*args)

        lib.reactor_robot_connect = slow_connect  # type: ignore[method-assign]
        future = Robot("robot-echo", local=True).connect()
        assert future.cancel()
        started.set()

        _eventually(lambda: lib.freed_connects == [7])
        assert lib.connect_cancelled.is_set()

    def test_a_robot_that_connects_as_it_is_cancelled_is_closed(self, lib: FakeRobotLib) -> None:
        robot = Robot("robot-echo", local=True)
        future: RobotFuture[Robot] = RobotFuture()
        wait = lib.reactor_robot_connect_wait

        def connected_as_cancelled(*args: Any) -> int:
            status = wait(*args)
            future._on_cancel(None)  # the library no longer listens
            future.cancel()
            return status

        lib.reactor_robot_connect_wait = connected_as_cancelled  # type: ignore[method-assign]
        robot._run_connect(lib, future)

        assert future.cancelled()
        assert lib.destroyed == [42]
        assert robot.session_id is None

    def test_connect_on_a_connected_robot_is_refused(self, robot: Robot) -> None:
        with pytest.raises(RuntimeError, match="already connected"):
            robot.connect()

    def test_a_closed_robot_connects_again(self, lib: FakeRobotLib, robot: Robot) -> None:
        robot.close()
        assert robot.connect().result(5) is robot
        assert robot.session_id == "sess_1"

    def test_close_cancels_a_connect_still_running(self, lib: FakeRobotLib) -> None:
        lib.connect_gate = threading.Event()
        robot = Robot("robot-echo", local=True)
        future = robot.connect()
        _eventually(lambda: lib.connect_config is not None)

        robot.close()

        assert future.cancelled()
        _eventually(lambda: lib.freed_connects == [7])
        assert lib.destroyed == []

    async def test_connect_is_awaited(self, lib: FakeRobotLib) -> None:
        robot = Robot("robot-echo", local=True)

        assert await robot.connect() is robot

        assert robot.session_id == "sess_1"
        robot.close()

    async def test_cancelling_the_task_awaiting_it_cancels_the_connect(
        self, lib: FakeRobotLib
    ) -> None:
        lib.connect_gate = threading.Event()
        robot = Robot("robot-echo", local=True)
        future = robot.connect()
        task = asyncio.ensure_future(future)
        await asyncio.sleep(0.05)

        task.cancel()

        with pytest.raises(asyncio.CancelledError):
            await task
        assert future.cancelled()
        await asyncio.to_thread(_eventually, lambda: lib.freed_connects == [7])
        assert lib.connect_cancelled.is_set()

    async def test_a_failed_connect_raises_from_await(self, lib: FakeRobotLib) -> None:
        lib.connect_status = _ffi.ROBOT_CORE_ERROR
        lib.error_message = b"session not found"

        with pytest.raises(RobotError, match="session not found"):
            await Robot("robot-echo", local=True).connect()


class TestContextManager:
    def test_with_connects_and_closes(self, lib: FakeRobotLib) -> None:
        with Robot("robot-echo", local=True) as robot:
            assert robot.session_id == "sess_1"
            assert lib.destroyed == []

        assert lib.destroyed == [42]
        assert robot.session_id is None

    def test_with_closes_on_an_exception(self, lib: FakeRobotLib) -> None:
        with pytest.raises(RuntimeError, match="lost the arm"):
            with Robot("robot-echo", local=True):
                raise RuntimeError("lost the arm")

        assert lib.destroyed == [42]

    def test_a_failed_connect_raises_and_runs_no_block(self, lib: FakeRobotLib) -> None:
        lib.connect_status = _ffi.ROBOT_UNKNOWN_CAMERA
        lib.error_message = b"camera 'wrist' is not a video input"
        ran = False

        with pytest.raises(UnknownCameraError):
            with Robot("robot-echo", local=True, cameras=["wrist"]):
                ran = True

        assert not ran
        assert lib.destroyed == []

    async def test_async_with_connects_and_closes(self, lib: FakeRobotLib) -> None:
        async with Robot("robot-echo", local=True) as robot:
            assert robot.session_id == "sess_1"

        assert lib.destroyed == [42]

    def test_a_library_without_the_accessors_still_connects_and_sends(
        self, lib: FakeRobotLib, monkeypatch: pytest.MonkeyPatch
    ) -> None:
        for name in _ffi.ROBOT_ACCESSORS:
            monkeypatch.delattr(FakeRobotLib, name)
        assert _ffi.has_robot(lib)
        assert not _ffi.has_robot_accessors(lib)

        robot = Robot("robot-echo", local=True)
        robot.connect().result(5)
        with robot.capture() as capture:
            capture.state({"joints": [0.0]})
        robot.send(capture)
        with pytest.raises(RobotError, match="newer libreactor_ffi"):
            _ = robot.session_id
        robot.close()

    def test_a_library_without_episode_runs_keeps_its_older_accessors(
        self, lib: FakeRobotLib, monkeypatch: pytest.MonkeyPatch
    ) -> None:
        for name in _ffi.ROBOT_EPISODE_RUN_FUNCTIONS:
            monkeypatch.delattr(FakeRobotLib, name)
        assert _ffi.has_robot_accessors(lib)
        assert not _ffi.has_robot_episode_runs(lib)

        robot = Robot("robot-echo", local=True).connect().result(5)
        assert robot.session_id == "sess_1"
        episode = robot.start_episode()
        with pytest.raises(RobotError, match="newer libreactor_ffi"):
            robot.run_episode(episode)
        assert robot.end_episode(episode) is True
        robot.close()

    def test_binding_a_library_without_episode_runs_binds_its_older_accessors(self) -> None:
        class Symbol:
            restype: Any = None
            argtypes: Any = None

        names = _ffi.ROBOT_FUNCTIONS + _ffi.ROBOT_ACCESSORS + _ffi.ROBOT_EPISODES
        old = type("OldLib", (), {name: Symbol() for name in names})()
        _ffi._bind_robot(old)  # type: ignore[arg-type]

        # Left unbound, its pointer would come back as a truncated int.
        assert old.reactor_robot_session_id.restype is ctypes.c_void_p
        assert old.reactor_robot_media_received.restype is ctypes.c_int
        assert old.reactor_robot_start_episode.restype is ctypes.c_int
        assert not _ffi.has_robot_episode_runs(old)


# ── capture and send ───────────────────────────────────────────────────────


class TestCaptureAndSend:
    def test_frames_and_state_of_one_capture_share_its_stamp(
        self, lib: FakeRobotLib, robot: Robot
    ) -> None:
        image = np.zeros((2, 3, 3), dtype=np.uint8)
        image[0, 0] = (1, 2, 3)

        with robot.capture() as cap:
            cap.frame("scene", image)
            cap.frame("wrist", b"\x07" * 12, width=2, height=2)
            cap.state({"joints": [0.5, 1.0]})
            robot.send(cap)

        (sent,) = lib.sent
        assert sent["state"] == {"joints": [0.5, 1.0]}
        assert sent["frames"]["scene"][:2] == (3, 2)
        assert sent["frames"]["scene"][2][:3] == b"\x01\x02\x03"
        assert sent["frames"]["wrist"] == (2, 2, b"\x07" * 12, cap.capture_time_us)
        assert sent["frames"]["scene"][3] == cap.capture_time_us
        assert cap.sent

    def test_two_captures_get_increasing_stamps(self, robot: Robot) -> None:
        first, second = robot.capture(), robot.capture()

        assert second.capture_time_us > first.capture_time_us

    def test_the_callers_buffer_can_be_reused_after_frame_returns(
        self, lib: FakeRobotLib, robot: Robot
    ) -> None:
        image = np.full((1, 1, 3), 9, dtype=np.uint8)
        cap = robot.capture()
        cap.frame("scene", image)
        image[:] = 0
        robot.send(cap)

        assert lib.sent[0]["frames"]["scene"][2] == b"\x09\x09\x09"

    def test_a_hardware_stamp_overrides_the_captures(self, lib: FakeRobotLib, robot: Robot) -> None:
        cap = robot.capture()
        cap.frame("scene", np.zeros((1, 1, 3), np.uint8), capture_time_us=5)
        robot.send(cap)

        assert lib.sent[0]["frames"]["scene"][3] == 5

    def test_a_refused_frame_raises_and_leaves_the_capture_usable(
        self, lib: FakeRobotLib, robot: Robot
    ) -> None:
        lib.error_message = b"wrong size"
        cap = robot.capture()

        with pytest.raises(InvalidArgumentError, match="wrong size"):
            cap.frame("scene", b"\x00" * 5, width=2, height=2)
        cap.frame("scene", b"\x00" * 12, width=2, height=2)
        robot.send(cap)

        assert "scene" in lib.sent[0]["frames"]

    def test_an_image_without_a_shape_needs_its_size(self, robot: Robot) -> None:
        with pytest.raises(ValueError, match="width and height"):
            robot.capture().frame("scene", b"\x00" * 12)

    def test_a_capture_can_be_sent_after_its_with_block_but_not_filled(
        self, lib: FakeRobotLib, robot: Robot
    ) -> None:
        with robot.capture() as cap:
            cap.state({"a": 1})

        with pytest.raises(RuntimeError, match="with block"):
            cap.state({"a": 2})
        robot.send(cap)

        assert lib.sent[0]["state"] == {"a": 1}

    def test_an_exception_in_the_with_block_releases_the_capture(
        self, lib: FakeRobotLib, robot: Robot
    ) -> None:
        with pytest.raises(KeyError):
            with robot.capture() as cap:
                raise KeyError("camera fell off")

        assert lib.freed_captures == [101]
        with pytest.raises(RuntimeError, match="already sent or released"):
            robot.send(cap)

    def test_a_capture_is_consumed_even_when_the_send_fails(
        self, lib: FakeRobotLib, robot: Robot
    ) -> None:
        lib.send_status = _ffi.ROBOT_NOT_CONNECTED
        lib.error_message = b"not connected"
        cap = robot.capture()

        with pytest.raises(NotConnectedError):
            robot.send(cap)
        with pytest.raises(RuntimeError, match="already sent"):
            robot.send(cap)
        cap.close()

        assert lib.freed_captures == []

    def test_close_destroys_the_robot_once(self, lib: FakeRobotLib, robot: Robot) -> None:
        robot.close()
        robot.close()

        assert lib.destroyed == [42]
        with pytest.raises(RuntimeError, match="closed"):
            robot.capture()

    def test_the_session_id_is_read_and_its_string_released(
        self, lib: FakeRobotLib, robot: Robot
    ) -> None:
        assert robot.session_id == "sess_1"
        assert len(lib.freed_strings) == 1

        lib.session_id = None
        assert robot.session_id is None

        robot.close()
        assert robot.session_id is None

    def test_media_received_reports_the_libraries_counts(
        self, lib: FakeRobotLib, robot: Robot
    ) -> None:
        assert robot.media_received == reactor_robot.MediaReceived(0, 0)

        lib.media = (3, 7)
        assert robot.media_received == reactor_robot.MediaReceived(video_frames=3, audio_frames=7)

        robot.close()
        with pytest.raises(RuntimeError, match="closed"):
            robot.media_received

    def test_a_wedged_destroy_keeps_the_callback_alive(
        self, lib: FakeRobotLib, robot: Robot
    ) -> None:
        lib.destroy_status = -1

        robot.close()

        assert robot._trampoline in reactor_robot._robot._WEDGED


# ── actions ────────────────────────────────────────────────────────────────


class TestActions:
    def test_without_a_loop_actions_run_on_the_thread_that_dispatches(
        self, lib: FakeRobotLib, robot: Robot
    ) -> None:
        seen: list[tuple[Actions, str]] = []
        robot.on_actions(lambda a: seen.append((a, threading.current_thread().name)))

        lib.deliver(0, 1010, [[1.0, 2.0], [3.0, 4.0]], names=["x", "y"], extra={"k": 1})
        lib.deliver(1, 1020, [[5.0, 6.0]])
        assert seen == []

        assert robot.dispatch() == 2
        (first, thread), (second, _) = seen
        assert thread == threading.current_thread().name
        assert first == Actions(
            step=0,
            capture_time_us=1010,
            chunk=((1.0, 2.0), (3.0, 4.0)),
            dt_ms=20.0,
            names=("x", "y"),
            extra={"k": 1},
            generate_ms=3.5,
            observation_age_ms=7.25,
            episode_id=None,
        )
        assert first.shape == (2, 2)
        assert (second.step, second.names, second.extra) == (1, None, {})

    def test_the_episode_of_a_chunk_is_read_and_zero_means_none(
        self, lib: FakeRobotLib, robot: Robot
    ) -> None:
        seen: list[Actions] = []
        robot.on_actions(seen.append)
        lib.deliver(0, 1, [[0.0]], episode_id=3)
        lib.deliver(1, 2, [[0.0]], episode_id=0)

        assert robot.dispatch() == 2
        assert [a.episode_id for a in seen] == [3, None]

    def test_dispatch_with_nothing_waiting_returns_zero(self, robot: Robot) -> None:
        assert robot.dispatch(timeout=0.01) == 0

    async def test_with_a_loop_actions_run_on_it_in_order(
        self, lib: FakeRobotLib, robot: Robot
    ) -> None:
        loop_thread = threading.current_thread()
        seen: list[int] = []
        threads: list[threading.Thread] = []
        done = asyncio.Event()

        async def on_actions(actions: Actions) -> None:
            seen.append(actions.step)
            threads.append(threading.current_thread())
            # A callback that yields still ends before the next one starts.
            await asyncio.sleep(0.01)
            seen.append(-actions.step - 1)
            if len(seen) == 6:
                done.set()

        robot.on_actions(on_actions)
        for step in range(3):
            lib.deliver(step, 1000 + step, [[0.0]])
        await asyncio.wait_for(done.wait(), 1.0)

        assert seen == [0, -1, 1, -2, 2, -3]
        assert threads == [loop_thread] * 3

    def test_a_raising_callback_does_not_stop_the_next(
        self, lib: FakeRobotLib, robot: Robot, caplog: pytest.LogCaptureFixture
    ) -> None:
        seen: list[int] = []

        def on_actions(actions: Actions) -> None:
            seen.append(actions.step)
            if actions.step == 0:
                raise ValueError("boom")

        robot.on_actions(on_actions)
        lib.deliver(0, 1, [[0.0]])
        lib.deliver(1, 2, [[0.0]])

        assert robot.dispatch() == 2
        assert seen == [0, 1]
        assert "boom" in caplog.text

    def test_two_threads_dispatching_never_overlap_and_keep_the_order(
        self, lib: FakeRobotLib, robot: Robot
    ) -> None:
        inside = threading.Event()
        release = threading.Event()
        seen: list[int] = []
        overlap: list[int] = []
        running = threading.Lock()

        def on_actions(actions: Actions) -> None:
            if not running.acquire(blocking=False):
                overlap.append(actions.step)
                return
            try:
                seen.append(actions.step)
                if actions.step == 0:
                    inside.set()
                    release.wait(5)
            finally:
                running.release()

        robot.on_actions(on_actions)
        lib.deliver(0, 1, [[0.0]])
        lib.deliver(1, 2, [[0.0]])
        first = threading.Thread(target=robot.dispatch)
        first.start()
        assert inside.wait(5)
        second = threading.Thread(target=robot.dispatch, kwargs={"timeout": 1.0})
        second.start()
        release.set()
        first.join(5)
        second.join(5)

        assert overlap == []
        assert seen == [0, 1]

    def test_actions_queued_for_dispatch_never_run_after_close(
        self, lib: FakeRobotLib, robot: Robot
    ) -> None:
        seen: list[int] = []
        robot.on_actions(lambda a: seen.append(a.step))
        lib.deliver(0, 1, [[0.0]])

        robot.close()

        assert robot.dispatch() == 0
        assert seen == []

    async def test_actions_queued_on_a_loop_never_run_after_close(
        self, lib: FakeRobotLib, robot: Robot
    ) -> None:
        seen: list[int] = []
        robot.on_actions(lambda a: seen.append(a.step))
        lib.deliver(0, 1, [[0.0]])  # queued on this loop, not run yet

        robot.close()
        await asyncio.sleep(0.05)

        assert seen == []

    def test_actions_without_a_callback_are_dropped(self, lib: FakeRobotLib, robot: Robot) -> None:
        robot.on_actions(lambda a: None)
        robot.on_actions(None)
        lib.deliver(0, 1, [[0.0]])

        assert robot.dispatch() == 0


# ── playback, holds and the connection ─────────────────────────────────────


class TestPlaybackHoldsAndConnection:
    def test_execute_set_before_connect_plays_each_row_on_the_library_thread(
        self, lib: FakeRobotLib
    ) -> None:
        rows: list[tuple[ActionRow, str]] = []
        robot = Robot("robot-echo", local=True)

        @robot.execute
        def play(row: ActionRow) -> None:
            rows.append((row, threading.current_thread().name))

        assert lib.execute_callback is None, "handed to the library as it connects"
        robot.connect().result(5)
        assert lib.execute_calls == 1
        lib.play(3, 0, [0.5, 1.5])
        lib.play(3, 1, [0.25, -1.0])

        (first, thread), (second, _) = rows
        assert thread == "fake-sdk-thread"
        assert first == ActionRow(
            step=3,
            index=0,
            rows=2,
            values=(0.5, 1.5),
            due_us=5_000,
            capture_time_us=5_000,
            dt_ms=20.0,
            episode_id=None,
        )
        assert not first.last and second.last
        assert second.values == (0.25, -1.0) and second.due_us == 25_000

    def test_execute_set_once_connected_is_handed_on_once_and_replaced_after(
        self, lib: FakeRobotLib, robot: Robot
    ) -> None:
        seen: list[str] = []
        robot.execute(lambda row: seen.append("a"))
        robot.execute(lambda row: seen.append("b"))
        assert lib.execute_calls == 1, "the library plays through one callback"
        lib.play(0, 0, [0.0])
        assert seen == ["b"]

    def test_execute_refuses_what_is_not_callable(self, robot: Robot) -> None:
        with pytest.raises(TypeError, match="callable"):
            robot.execute(3)

    def test_a_raising_row_callback_is_logged(
        self, lib: FakeRobotLib, robot: Robot, caplog: pytest.LogCaptureFixture
    ) -> None:
        def play(row: ActionRow) -> None:
            raise ValueError("arm fault")

        robot.execute(play)
        lib.play(0, 0, [0.0])
        assert "arm fault" in caplog.text

    def test_holds_without_a_loop_reach_the_callback_on_the_library_thread(
        self, lib: FakeRobotLib, robot: Robot
    ) -> None:
        holds: list[tuple[Hold, str]] = []
        robot.on_hold(lambda h: holds.append((h, threading.current_thread().name)))
        lib.hold(b"disconnected", -1, None)
        lib.hold(b"actions_failed", 4, b"step 5: boom")

        assert [h for h, _ in holds] == [
            Hold(reason="disconnected", since_us=9_000, last_step=None, detail=None),
            Hold(reason="actions_failed", since_us=9_000, last_step=4, detail="step 5: boom"),
        ]
        assert {t for _, t in holds} == {"fake-sdk-thread"}
        robot.on_hold(None)
        lib.hold(b"no_actions", 4, None)
        assert len(holds) == 2

    def test_a_lost_session_fails_the_captures_still_waiting(self, lib: FakeRobotLib) -> None:
        robot = Robot("robot-echo", local=True)
        robot.connect().result(5)
        try:
            with robot.capture() as capture:
                capture.state({"joints": [0.0]})
            pending = robot.send(capture)

            lib.connection(b"disconnected", 0, b"sess_1", b"the session stopped being ready")

            with pytest.raises(NotConnectedError, match="lost its session"):
                pending.result(1)
        finally:
            robot.close()

    async def test_connection_events_run_on_the_loop_they_were_set_with(
        self, lib: FakeRobotLib
    ) -> None:
        robot = await Robot("robot-echo", local=True).connect()
        events: list[ConnectionEvent] = []
        threads: list[threading.Thread] = []
        done = asyncio.Event()

        @robot.on_connection
        async def follow(event: ConnectionEvent) -> None:
            events.append(event)
            threads.append(threading.current_thread())
            if event.state == "reconnected":
                done.set()

        lib.connection(b"disconnected", 0, b"sess_1", b"the session stopped being ready")
        lib.connection(b"reconnecting", 1, b"sess_1", b"in 250 ms")
        lib.connection(b"reconnected", 1, b"sess_1", None)
        await asyncio.wait_for(done.wait(), 1.0)

        assert [(e.state, e.attempt) for e in events] == [
            ("disconnected", 0),
            ("reconnecting", 1),
            ("reconnected", 1),
        ]
        assert events[0] == ConnectionEvent(
            state="disconnected",
            attempt=0,
            session_id="sess_1",
            detail="the session stopped being ready",
        )
        assert events[2].detail is None
        assert threads == [threading.current_thread()] * 3
        robot.close()

    async def test_an_async_callback_ends_before_the_next_of_its_stream_starts(
        self, lib: FakeRobotLib
    ) -> None:
        robot = await Robot("robot-echo", local=True).connect()
        release = asyncio.Event()
        connection: list[str] = []
        holds: list[str] = []

        @robot.on_connection
        async def follow(event: ConnectionEvent) -> None:
            connection.append(f"start {event.state}")
            if event.state == "disconnected":
                await release.wait()
            connection.append(f"end {event.state}")

        @robot.on_hold
        async def rest(hold: Hold) -> None:
            holds.append(f"start {hold.reason}")
            if hold.reason == "disconnected":
                await release.wait()
            holds.append(f"end {hold.reason}")

        lib.connection(b"disconnected", 0, b"sess_1", b"the session stopped being ready")
        lib.connection(b"reconnected", 1, b"sess_1", None)
        lib.hold(b"disconnected", -1, None)
        lib.hold(b"no_actions", 4, None)
        await asyncio.sleep(0.05)
        # Each stream waits for its first callback to end.
        assert connection == ["start disconnected"]
        assert holds == ["start disconnected"]

        release.set()
        for _ in range(100):
            if len(connection) == 4 and len(holds) == 4:
                break
            await asyncio.sleep(0.01)
        assert connection == [
            "start disconnected",
            "end disconnected",
            "start reconnected",
            "end reconnected",
        ]
        assert holds == [
            "start disconnected",
            "end disconnected",
            "start no_actions",
            "end no_actions",
        ]
        robot.close()

    def test_action_timeout_and_reconnect_reach_the_configuration(self, lib: FakeRobotLib) -> None:
        Robot(
            "robot-echo",
            local=True,
            action_timeout_ms=None,
            reconnect={"initial_ms": 50, "max_attempts": 3},
        ).connect().result(5)
        assert lib.connect_config is not None
        assert lib.connect_config["action_timeout_ms"] is None
        assert lib.connect_config["reconnect"] == {"initial_ms": 50, "max_attempts": 3}

        Robot("robot-echo", local=True, reconnect=False).connect().result(5)
        assert lib.connect_config["reconnect"] is False

    def test_a_bad_action_timeout_or_reconnect_is_refused(self) -> None:
        with pytest.raises(ValueError, match="action_timeout_ms"):
            Robot("robot-echo", action_timeout_ms=-1)
        with pytest.raises(ValueError, match="unknown keys"):
            Robot("robot-echo", reconnect={"tries": 3})
        with pytest.raises(ValueError, match="max_ms"):
            Robot("robot-echo", reconnect={"max_ms": 1.5})
        with pytest.raises(TypeError, match="reconnect"):
            Robot("robot-echo", reconnect="yes")


# ── episodes ───────────────────────────────────────────────────────────────


class TestEpisodes:
    def test_the_block_starts_the_episode_with_its_fields_and_ends_it(
        self, lib: FakeRobotLib, robot: Robot
    ) -> None:
        with robot.episode(task="pick the cube", seed=7, metadata={"operator": "a"}) as ep:
            assert ep == reactor_robot.Episode(
                id=1, task="pick the cube", seed=7, metadata={"operator": "a"}
            )
            assert lib.running_episode == 1
        assert lib.episode_calls == [
            ("start", {"task": "pick the cube", "seed": 7, "metadata": {"operator": "a"}}),
            ("end", (1, 0)),
        ]
        assert lib.running_episode is None

    def test_an_episode_with_nothing_asked_sends_no_field(
        self, lib: FakeRobotLib, robot: Robot
    ) -> None:
        with robot.episode() as ep:
            assert (ep.task, ep.seed, ep.metadata) == (None, None, {})
        assert lib.episode_calls[0] == ("start", {})

    def test_an_exception_in_the_block_ends_the_episode_as_aborted_and_propagates(
        self, lib: FakeRobotLib, robot: Robot
    ) -> None:
        with pytest.raises(ValueError, match="gripper stuck"):
            with robot.episode(task="pick the cube"):
                raise ValueError("gripper stuck")
        assert lib.episode_calls[-1] == ("end", (1, 1))

    def test_a_failed_end_on_the_way_out_of_an_exception_does_not_hide_it(
        self, lib: FakeRobotLib, robot: Robot, caplog: pytest.LogCaptureFixture
    ) -> None:
        with pytest.raises(ValueError, match="gripper stuck"):
            with robot.episode():
                lib.episode_status = _ffi.ROBOT_NOT_CONNECTED
                raise ValueError("gripper stuck")
        assert "could not end episode 1 as aborted" in caplog.text

    def test_an_episode_that_already_ended_is_left_as_it_is(
        self, lib: FakeRobotLib, robot: Robot
    ) -> None:
        with robot.episode() as ep:
            lib.running_episode = None  # the model's step limit ended it
        assert lib.episode_calls[-1] == ("end", (ep.id, 0))
        assert robot.end_episode(ep) is False

    def test_a_refused_start_raises_and_runs_no_block(
        self, lib: FakeRobotLib, robot: Robot
    ) -> None:
        lib.episode_status = _ffi.ROBOT_CORE_ERROR
        lib.error_message = b"command 'start_episode' failed (episode_running)"
        ran = False
        with pytest.raises(RobotError, match="episode_running"):
            with robot.episode():
                ran = True
        assert not ran
        assert [call for call, _ in lib.episode_calls] == ["start"]

    async def test_the_async_block_starts_and_ends_off_the_loop(
        self, lib: FakeRobotLib, robot: Robot
    ) -> None:
        loop_thread = threading.current_thread()
        threads: list[threading.Thread] = []
        start, end = lib.reactor_robot_start_episode, lib.reactor_robot_end_episode

        def start_off_loop(*args: Any) -> int:
            threads.append(threading.current_thread())
            return start(*args)

        def end_off_loop(*args: Any) -> int:
            threads.append(threading.current_thread())
            return end(*args)

        lib.reactor_robot_start_episode = start_off_loop  # type: ignore[method-assign]
        lib.reactor_robot_end_episode = end_off_loop  # type: ignore[method-assign]
        with pytest.raises(RuntimeError, match="lost the arm"):
            async with robot.episode(task="pick the cube", seed=3) as ep:
                assert (ep.id, ep.task, ep.seed) == (1, "pick the cube", 3)
                raise RuntimeError("lost the arm")
        assert lib.episode_calls[-1] == ("end", (1, 1))
        assert len(threads) == 2 and loop_thread not in threads

    async def test_a_cancelled_async_entry_ends_the_episode_it_started_as_aborted(
        self, lib: FakeRobotLib, robot: Robot
    ) -> None:
        called, release = threading.Event(), threading.Event()
        start = lib.reactor_robot_start_episode

        def slow_start(*args: Any) -> int:
            called.set()
            release.wait(timeout=5)
            return start(*args)

        lib.reactor_robot_start_episode = slow_start  # type: ignore[method-assign]
        ran = False

        async def block() -> None:
            nonlocal ran
            async with robot.episode(task="pick the cube"):
                ran = True

        task = asyncio.ensure_future(block())
        assert await asyncio.to_thread(called.wait, 5)
        task.cancel()
        await asyncio.sleep(0.01)
        assert not task.done(), "the cancellation waits for the start under way"
        release.set()
        with pytest.raises(asyncio.CancelledError):
            await task
        assert not ran
        assert lib.episode_calls == [("start", {"task": "pick the cube"}), ("end", (1, 1))]
        assert lib.running_episode is None

    def test_a_library_without_the_episode_functions_keeps_its_older_accessors(
        self, lib: FakeRobotLib, monkeypatch: pytest.MonkeyPatch
    ) -> None:
        for name in _ffi.ROBOT_EPISODES:
            monkeypatch.delattr(FakeRobotLib, name)
        assert _ffi.has_robot_accessors(lib)
        assert not _ffi.has_robot_episodes(lib)

        robot = Robot("robot-echo", local=True).connect().result(5)
        assert robot.session_id == "sess_1"
        assert robot.media_received.video_frames == 0
        with pytest.raises(RobotError, match="newer libreactor_ffi"):
            robot.start_episode()
        with pytest.raises(RobotError, match="newer libreactor_ffi"):
            robot.end_episode(1)
        robot.close()

    def test_binding_a_library_without_the_episode_functions_binds_its_older_accessors(
        self,
    ) -> None:
        class Symbol:
            restype: Any = None
            argtypes: Any = None

        names = _ffi.ROBOT_FUNCTIONS + _ffi.ROBOT_ACCESSORS
        old = type("OldLib", (), {name: Symbol() for name in names})()
        _ffi._bind_robot(old)  # type: ignore[arg-type]

        assert old.reactor_robot_session_id.restype is ctypes.c_void_p
        assert old.reactor_robot_media_received.restype is ctypes.c_int
        assert not _ffi.has_robot_episodes(old)

    def test_a_closed_robot_starts_no_episode(self, robot: Robot) -> None:
        robot.close()
        with pytest.raises(RuntimeError, match="closed"):
            robot.start_episode()


class TestRunEpisodes:
    def test_run_episodes_sets_the_scene_before_each_and_returns_a_result_per_episode(
        self, robot: Robot, lib: FakeRobotLib
    ) -> None:
        def before_each(index: int) -> None:
            # The scene is set while no episode runs.
            assert lib.running_episode is None
            lib.episode_calls.append(("before_each", index))

        results = robot.run_episodes("pick the cube", 3, before_each, max_steps=20)

        assert [r.episode.id for r in results] == [1, 2, 3]
        assert all(r.episode.task == "pick the cube" for r in results)
        assert [(r.result, r.steps, r.reached_max_steps) for r in results] == [
            ("aborted", 20, True)
        ] * 3
        assert all(r.duration_ms == 125.5 for r in results)
        assert lib.episode_calls == [
            call
            for i in range(3)
            for call in (
                ("before_each", i),
                ("start", {"task": "pick the cube"}),
                ("run", (i + 1, 20)),
            )
        ]
        assert lib.runs == {}
        assert len(lib.freed_runs) == 3

    def test_an_episode_runs_until_it_ends_with_no_limit_of_the_robots_own(
        self, robot: Robot, lib: FakeRobotLib
    ) -> None:
        with robot.episode(task="pick the cube") as ep:
            result = ep.run()
        assert lib.episode_calls[1] == ("run", (1, -1))
        assert (result.episode, result.result, result.steps) == (ep, "success", 7)
        assert result.reached_max_steps is False
        # The episode had ended: leaving the block sends nothing more.
        assert lib.episode_calls[-1] == ("end", (1, 0))

    def test_the_robot_keeps_sending_while_an_episode_runs(
        self, robot: Robot, lib: FakeRobotLib
    ) -> None:
        sent = threading.Event()

        def send_from_another_thread() -> None:
            def send() -> None:
                with robot.capture() as cap:
                    cap.state({"q": [0.0]})
                    robot.send(cap)
                sent.set()

            thread = threading.Thread(target=send)
            thread.start()
            thread.join(timeout=5)

        lib.on_wait = send_from_another_thread
        robot.start_episode().run(max_steps=1)

        assert sent.is_set(), "send() waited on the running episode"
        assert len(lib.sent) == 1

    def test_a_robot_that_lost_its_session_raises_and_releases_the_run(
        self, robot: Robot, lib: FakeRobotLib
    ) -> None:
        episode = robot.start_episode()
        lib.run_status = _ffi.ROBOT_NOT_CONNECTED
        lib.error_message = b"the robot disconnected while episode 1 ran"
        with pytest.raises(NotConnectedError, match="disconnected"):
            episode.run()
        assert lib.runs == {}

    def test_the_first_error_stops_the_runs(self, robot: Robot, lib: FakeRobotLib) -> None:
        def before_each(index: int) -> None:
            if index == 1:
                raise RuntimeError("the scene could not be reset")

        with pytest.raises(RuntimeError, match="reset"):
            robot.run_episodes(None, 3, before_each)
        assert [call for call, _ in lib.episode_calls] == ["start", "run"]

    def test_arguments_out_of_range_are_refused(self, robot: Robot, lib: FakeRobotLib) -> None:
        with pytest.raises(InvalidArgumentError, match="max_steps"):
            robot.start_episode().run(max_steps=-1)
        with pytest.raises(ValueError, match="count"):
            robot.run_episodes(None, -1)
        with pytest.raises(RuntimeError, match="not started by a Robot"):
            reactor_robot.Episode(id=1, task=None, seed=None, metadata={}).run()


class TestEpisodeResults:
    def test_an_episodes_steps_are_read_with_every_field(
        self, robot: Robot, lib: FakeRobotLib
    ) -> None:
        episode = robot.start_episode(task="pick the cube")
        (step,) = episode.steps()
        assert isinstance(step, reactor_robot.EpisodeStep)
        assert (step.number, step.step) == (5, 4)
        assert (step.capture_time_us, step.episode_id) == (1_000_200, episode.id)
        assert step.chunk == [[0.5, 1.5]]
        assert step.names == ["j0", "j1"]
        assert step.capture_to_action_ms is None
        assert step.skew_us == {"scene": 0}
        assert step.files == (reactor_robot.StepFile("step.json", "application/json", 300),)
        assert step.raw["future_field"] == 1
        assert "files" not in step.raw and "number" not in step.raw
        assert lib.freed_strings, "the library's string is released"

    def test_an_episode_is_recorded_to_the_directory_asked_for(
        self, robot: Robot, lib: FakeRobotLib, tmp_path: Path
    ) -> None:
        episode = robot.start_episode()
        recording = episode.record(tmp_path / "ep")
        assert lib.recorded == [(episode.id, str(tmp_path / "ep"))]
        assert recording.path == tmp_path / "ep"
        assert recording.session_id == "sess_1"
        assert recording.episode["result"] == "success"
        assert (recording.cameras, recording.steps) == (["scene"], [4, 5])
        # By its id as well as by the episode.
        robot.record_episode(7, "elsewhere")
        assert lib.recorded[-1] == (7, "elsewhere")

    def test_a_failed_read_raises_with_the_library_message(
        self, robot: Robot, lib: FakeRobotLib
    ) -> None:
        lib.results_status = _ffi.ROBOT_CORE_ERROR
        lib.error_message = b"session sess_1 has no step results"
        with pytest.raises(RobotError, match="no step results"):
            robot.episode_steps(1)
        lib.results_status = _ffi.ROBOT_INVALID_ARGUMENT
        lib.error_message = b"ep is not empty"
        with pytest.raises(InvalidArgumentError, match="not empty"):
            robot.record_episode(1, "ep")

    def test_an_episode_not_started_by_a_robot_has_no_results(self) -> None:
        episode = reactor_robot.Episode(id=1, task=None, seed=None, metadata={})
        with pytest.raises(RuntimeError, match="not started by a Robot"):
            episode.steps()
        with pytest.raises(RuntimeError, match="not started by a Robot"):
            episode.record("ep")


# ── against the real library ─────────────────────────────────────────────


def _library_available() -> bool:
    try:
        return Path(_ffi._find_lib()).is_file()
    except FileNotFoundError:
        return False


needs_library = pytest.mark.skipif(
    not _library_available(),
    reason="libreactor_ffi not built; run `cargo build -p reactor-ffi --release`",
)


@needs_library
class TestRealLibrary:
    def test_the_library_exports_every_robot_function(self) -> None:
        assert _ffi.has_robot(_ffi.get_lib())

    def test_the_clock_never_goes_back(self) -> None:
        readings = [reactor_robot.now_us() for _ in range(1000)]

        assert readings == sorted(readings)
        assert readings[0] >= 0

    def test_a_config_the_library_refuses_is_an_invalid_argument(self) -> None:
        lib = _ffi.get_lib()
        handle, error = ctypes.c_void_p(), ctypes.c_void_p()

        status = lib.reactor_robot_connect(
            b'{"model": "m"}', ctypes.byref(handle), ctypes.byref(error)
        )
        with pytest.raises(InvalidArgumentError, match="api_url"):
            reactor_robot._robot._check(lib, status, error)
        assert handle.value is None

    def test_null_handles_are_answered_not_crashed_on(self) -> None:
        lib = _ffi.get_lib()

        robot, error = ctypes.c_void_p(), ctypes.c_void_p()
        status = lib.reactor_robot_connect_wait(
            None, ctypes.c_int64(0), ctypes.byref(robot), ctypes.byref(error)
        )
        with pytest.raises(InvalidArgumentError, match="null"):
            reactor_robot._robot._check(lib, status, error)
        lib.reactor_robot_connect_cancel(None)
        lib.reactor_robot_connect_free(None)

        assert lib.reactor_robot_capture_begin(None) is None
        assert lib.reactor_capture_time_us(None) == -1
        assert lib.reactor_robot_on_actions(None, None, None) == _ffi.ROBOT_INVALID_ARGUMENT
        assert lib.reactor_robot_execute(None, None, None) == _ffi.ROBOT_INVALID_ARGUMENT
        assert lib.reactor_robot_on_hold(None, None, None) == _ffi.ROBOT_INVALID_ARGUMENT
        assert lib.reactor_robot_on_connection(None, None, None) == _ffi.ROBOT_INVALID_ARGUMENT
        assert lib.reactor_robot_destroy(None) == 0
        assert lib.reactor_robot_session_id(None) is None
        video, audio = ctypes.c_uint64(), ctypes.c_uint64()
        status = lib.reactor_robot_media_received(None, ctypes.byref(video), ctypes.byref(audio))
        assert status == _ffi.ROBOT_INVALID_ARGUMENT
        error = ctypes.c_void_p()
        status = lib.reactor_robot_send(None, None, ctypes.byref(error))
        with pytest.raises(RobotError, match="null"):
            reactor_robot._robot._check(lib, status, error)
        status = lib.reactor_robot_send_pending(None, None, None, None, ctypes.byref(error))
        with pytest.raises(RobotError, match="null"):
            reactor_robot._robot._check(lib, status, error)
        assert lib.reactor_robot_episode_run(None, 1, -1) is None
        result = ctypes.c_void_p()
        status = lib.reactor_episode_run_wait(None, ctypes.byref(result), ctypes.byref(error))
        with pytest.raises(RobotError, match="null"):
            reactor_robot._robot._check(lib, status, error)
        lib.reactor_episode_run_free(None)
