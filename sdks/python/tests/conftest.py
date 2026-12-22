"""Shared guards and fakes for the test suite.

The guard below exists because getting it wrong does not fail a test — it kills the
interpreter, and takes every result after it with it.

The robot's faked `libreactor_robot` after it, with its `lib` and `robot`
fixtures, is shared by the robot suites that run against it.
"""

from __future__ import annotations

import ctypes
import json
import threading
import time
from typing import Any

import pytest

from reactor_sdk import Reactor, _ffi, client
from reactor_sdk.robot import Robot


@pytest.fixture(autouse=True, scope="session")
def _never_destroy_a_fabricated_handle() -> object:
    """Stop `__del__` handing a test's fake handle to the real `reactor_destroy`.

    Tests that need a client to look connected assign `_handle` directly, since a
    real one costs a session. That integer then looks exactly like a live pointer
    to `__del__`, and dereferencing it is a segmentation fault.

    Patching `_destroy_handle` per test does not cover it. Nothing says when the
    client is collected: a `pytest.raises` keeps the traceback, the traceback keeps
    the frame, and the frame keeps the client — so it is a later generational GC,
    long after that test's patch was undone, that reaches `__del__`. It fails as a
    crash in an unrelated test, or not at all, depending on timing that differs
    between a laptop and CI.

    So the guard is session-wide, and precise about what it skips: a client whose
    handle did not come from `_create_handle` never registered in `_LIVE_CLIENTS`,
    which is exactly the fabricated ones. Every real client still takes the real
    path, so this hides nothing that `_destroy_handle` does.
    """
    real_destroy = Reactor._destroy_handle

    def destroy_unless_fabricated(self: Reactor) -> None:
        if self._handle is not None and self not in client._LIVE_CLIENTS:
            self._handle = None
            return
        real_destroy(self)

    # Installed for good, deliberately: restoring it at session teardown put the
    # hole back at the worst moment. A fabricated client still referenced when the
    # session ends — a fixture value, a traceback pytest is holding — is collected
    # *after* teardown, so the restore handed exactly those to the real
    # reactor_destroy and the run ended in a segfault after every test had passed.
    #
    # Nothing needs the unpatched method afterwards. The atexit hook closes real
    # clients, and they are in `_LIVE_CLIENTS`, so the guard sends them down the
    # real path anyway.
    Reactor._destroy_handle = destroy_unless_fabricated  # type: ignore[method-assign]
    yield


# ── the robot's faked library ─────────────────────────────────────────────


def _value(arg: Any) -> Any:
    """What a ctypes scalar argument holds, as the library would read it."""
    return arg.value if hasattr(arg, "value") else arg


class FakeRobotLib:
    """The robot half of the C ABI, plus `reactor_robot_free_string`."""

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
        self.episode_callback: Any = None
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
        self.episodes_runs: dict[int, tuple[bytes | None, int, int, Any]] = {}
        self.freed_episodes_runs: list[int] = []
        self.results_status = _ffi.ROBOT_OK
        self.recorded: list[tuple[int, str]] = []
        # What reactor_robot_executed answers: the step reported, or a failure.
        self.executed_status = _ffi.ROBOT_OK
        self.executed_step = 7
        self.executed_rows: list[int] = []
        self._next = 100
        self._strings: list[Any] = []

    # -- errors ------------------------------------------------------------

    def _fail(self, error_out: Any, status: int) -> int:
        buf = ctypes.create_string_buffer(self.error_message)
        self._strings.append(buf)
        error_out._obj.value = ctypes.addressof(buf)
        return status

    def reactor_robot_free_string(self, ptr: Any) -> None:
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

    def reactor_robot_executed(self, robot, rows, step_out, error_out) -> int:
        assert _value(robot) == 42
        if self.executed_status != _ffi.ROBOT_OK:
            return self._fail(error_out, self.executed_status)
        self.executed_rows.append(_value(rows))
        step_out._obj.value = self.executed_step
        return _ffi.ROBOT_OK

    def reactor_robot_on_hold(self, robot, callback, user_data) -> int:
        self.hold_callback = callback
        return _ffi.ROBOT_OK

    def reactor_robot_on_episode(self, robot, callback, user_data) -> int:
        self.episode_callback = callback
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

    def reactor_robot_episodes_run(
        self, robot, start_json, count, max_steps, before_each, user_data, run_out, error_out
    ) -> int:
        assert _value(robot) == 42
        self._next += 1
        self.episodes_runs[self._next] = (
            start_json,
            _value(count),
            _value(max_steps),
            before_each,
        )
        run_out._obj.value = self._next
        return _ffi.ROBOT_OK

    def reactor_episodes_run_wait(self, run, results_out, error_out) -> int:
        """The library's loop: before_each, then each episode started and
        run, through the fake's own entry points; the first error stops it."""
        start_json, count, max_steps, before_each = self.episodes_runs[_value(run)]
        results = []
        for index in range(count):
            if before_each:
                message = ctypes.c_void_p()
                if before_each(index, ctypes.pointer(message), None) != 0:
                    self.error_message = f"before_each({index}) stopped the run".encode()
                    return self._fail(error_out, _ffi.ROBOT_CANCELLED)
            episode_id = ctypes.c_uint64()
            status = self.reactor_robot_start_episode(
                42, start_json, ctypes.byref(episode_id), error_out
            )
            if status != _ffi.ROBOT_OK:
                return status
            one = self.reactor_robot_episode_run(42, episode_id, max_steps)
            result = ctypes.c_void_p()
            try:
                status = self.reactor_episode_run_wait(one, ctypes.byref(result), error_out)
            finally:
                self.reactor_episode_run_free(one)
            if status != _ffi.ROBOT_OK:
                return status
            results.append(json.loads(ctypes.string_at(result.value)))
        self._json_out(results_out, results)
        return _ffi.ROBOT_OK

    def reactor_episodes_run_free(self, run: Any) -> None:
        self.freed_episodes_runs.append(_value(run))
        del self.episodes_runs[_value(run)]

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

    def boundary(self, boundary: dict[str, Any]) -> None:
        """Hand one episode boundary to the episode callback, from another
        thread."""
        self._on_thread(lambda: self.episode_callback(json.dumps(boundary).encode(), None))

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
    monkeypatch.setattr(_ffi, "get_robot_lib", lambda: fake)
    return fake


@pytest.fixture
def robot(lib: FakeRobotLib) -> Robot:
    return Robot("robot-echo", local=True, api_url="http://localhost:8080").connect().result(5)


def _eventually(condition: Any, timeout: float = 5.0) -> None:
    deadline = time.monotonic() + timeout
    while not condition():
        assert time.monotonic() < deadline, "timed out"
        time.sleep(0.005)
