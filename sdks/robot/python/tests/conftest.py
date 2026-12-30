"""Shared fakes for the robot SDK's test suite.

The robot's faked `libreactor_robot`, with its `lib` and `robot` fixtures, is
shared by the robot suites that run against it. The operator's faked library
after it is shared by the Operator and Participant suites, which set their own
`lib` fixture to it.
"""

from __future__ import annotations

import collections
import ctypes
import json
import threading
import time
from collections.abc import Callable
from typing import Any

import pytest

from reactor_robot import Robot, _ffi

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
        # Each run's progress across waits: the episodes that finished, the
        # episode in progress, and whether it was cancelled.
        self.episodes_progress: dict[int, dict[str, Any]] = {}
        self.cancelled_episodes_runs: list[int] = []
        # The run's episode `block_in` (from 1) runs until the run is
        # cancelled; `blocked` is set once it runs.
        self.block_in: int | None = None
        self.blocked = threading.Event()
        self.cancelled_run = threading.Event()
        # The run's episode `fail_in` (from 1) fails with this status.
        self.fail_in: int | None = None
        self.episodes_waits: list[int] = []
        self.stops = 0
        # While set and not released, end_episode waits on the network.
        self.end_gate: threading.Event | None = None
        self.ending = threading.Event()
        self.results_status = _ffi.ROBOT_OK
        self.recorded: list[tuple[int, str]] = []
        # What reactor_robot_executed answers: the step reported, or a failure.
        self.executed_status = _ffi.ROBOT_OK
        self.executed_step = 7
        self.executed_rows: list[int] = []
        # The halts and resumes, in order: ("halt", detail, timeout_ms) or
        # ("resume",); `halted` as the library has it. `quiet` is what a halt
        # answers for each timeout; `before_resume` runs inside a resume.
        self.halts: list[tuple[Any, ...]] = []
        self.halted = False
        self.quiet: Callable[[int], bool] = lambda timeout_ms: True
        self.before_resume: Callable[[], object] | None = None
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

    def reactor_robot_halt(self, robot, detail, timeout_ms, quiet_out) -> int:
        assert _value(robot) == 42
        timeout_ms = _value(timeout_ms)
        self.halts.append(("halt", detail, timeout_ms))
        self.halted = True
        if quiet_out is not None:
            quiet_out._obj.value = 1 if self.quiet(timeout_ms) else 0
        return _ffi.ROBOT_OK

    def reactor_robot_resume(self, robot) -> int:
        assert _value(robot) == 42
        if self.before_resume is not None:
            self.before_resume()
        self.halts.append(("resume",))
        self.halted = False
        return _ffi.ROBOT_OK

    def reactor_robot_halted(self, robot, halted_out) -> int:
        assert _value(robot) == 42
        halted_out._obj.value = 1 if self.halted else 0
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
        if self.end_gate is not None:
            self.ending.set()
            self.end_gate.wait()
        if self.episode_status != _ffi.ROBOT_OK:
            return self._fail(error_out, self.episode_status)
        ended = self.running_episode == episode_id
        if ended:
            self.running_episode = None
        ended_out._obj.value = int(ended)
        return _ffi.ROBOT_OK

    def reactor_robot_end_episode_with(
        self, robot, episode_id, end_json, ended_out, error_out
    ) -> int:
        """As `reactor_robot_end_episode`, noting what was declared in place of
        the aborted flag."""
        declared = json.loads(end_json)
        status = self.reactor_robot_end_episode(robot, episode_id, 0, ended_out, error_out)
        self.episode_calls[-1] = ("end", (_value(episode_id), declared))
        return status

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

    def reactor_episodes_run_wait(self, run, timeout_ms, results_out, error_out) -> int:
        """The library's loop: before_each, then each episode started and
        run, through the fake's own entry points. The first error, or a
        cancel, stops it and aborts the episode in progress; the episodes
        that finished are stored either way."""
        start_json, count, max_steps, before_each = self.episodes_runs[_value(run)]
        self.episodes_waits.append(_value(timeout_ms))
        progress = self.episodes_progress.setdefault(
            _value(run), {"results": [], "running": None, "cancelled": False}
        )
        results = progress["results"]

        def stopped(status: int) -> int:
            if progress["running"] is not None:
                ended = ctypes.c_int()
                self.reactor_robot_end_episode(
                    42, progress["running"], 1, ctypes.byref(ended), None
                )
            self._json_out(results_out, results)
            return status

        if progress["cancelled"]:
            self.error_message = b"the run of episodes was cancelled"
            self._fail(error_out, _ffi.ROBOT_CANCELLED)
            return stopped(_ffi.ROBOT_CANCELLED)
        for index in range(len(results), count):
            if before_each:
                message = ctypes.c_void_p()
                if before_each(index, ctypes.pointer(message), None) != 0:
                    self.error_message = f"before_each({index}) stopped the run".encode()
                    self._fail(error_out, _ffi.ROBOT_CANCELLED)
                    return stopped(_ffi.ROBOT_CANCELLED)
            episode_id = ctypes.c_uint64()
            status = self.reactor_robot_start_episode(
                42, start_json, ctypes.byref(episode_id), error_out
            )
            if status != _ffi.ROBOT_OK:
                return stopped(status)
            progress["running"] = episode_id.value
            if self.block_in == index + 1:
                self.blocked.set()
                self.cancelled_run.wait()
                self.error_message = b"the run of episodes was cancelled"
                self._fail(error_out, _ffi.ROBOT_CANCELLED)
                return stopped(_ffi.ROBOT_CANCELLED)
            if self.fail_in == index + 1:
                self.error_message = f"episode {index + 1} failed".encode()
                self._fail(error_out, _ffi.ROBOT_CORE_ERROR)
                return stopped(_ffi.ROBOT_CORE_ERROR)
            one = self.reactor_robot_episode_run(42, episode_id, max_steps)
            result = ctypes.c_void_p()
            try:
                status = self.reactor_episode_run_wait(one, ctypes.byref(result), error_out)
            finally:
                self.reactor_episode_run_free(one)
            if status != _ffi.ROBOT_OK:
                return stopped(status)
            progress["running"] = None
            results.append(json.loads(ctypes.string_at(result.value)))
        self._json_out(results_out, results)
        return _ffi.ROBOT_OK

    def reactor_episodes_run_cancel(self, run: Any) -> None:
        self.cancelled_episodes_runs.append(_value(run))
        self.episodes_progress.setdefault(
            _value(run), {"results": [], "running": None, "cancelled": False}
        )["cancelled"] = True
        self.cancelled_run.set()

    def reactor_episodes_run_free(self, run: Any) -> None:
        self.freed_episodes_runs.append(_value(run))
        del self.episodes_runs[_value(run)]
        self.episodes_progress.pop(_value(run), None)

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
        self.stops += 1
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
        capture_to_action_ms: float | None = None,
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
                capture_to_action_ms=capture_to_action_ms or 0.0,
                has_capture_to_action_ms=int(capture_to_action_ms is not None),
            )
            self.callback(ctypes.pointer(raw), None)

        thread = threading.Thread(target=run, name="fake-sdk-thread")
        thread.start()
        thread.join()

    def _on_thread(self, run: Any) -> None:
        thread = threading.Thread(target=run, name="fake-sdk-thread")
        thread.start()
        thread.join()

    def play(self, step: int, index: int, values: list[float], rows: int = 2) -> int:
        """Hand one row to the execute callback, from another thread, and
        return what it answered: `_ffi.ROW_PLAYED` or another value."""
        answered: list[int] = []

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
            answered.append(self.execute_callback(ctypes.pointer(raw), None))

        self._on_thread(run)
        return answered[0]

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


# ── the operator's faked library ──────────────────────────────────────────


class FakeOperatorLib:
    """The operator half of the C ABI, plus `reactor_robot_free_string`."""

    CAMERAS = ("scene", "wrist")
    OUTPUTS = ("main_video", "scene_view", "wrist_view")

    def __init__(self) -> None:
        self.connect_config: dict[str, Any] | None = None
        self.connect_status = _ffi.ROBOT_OK
        self.watch_status = _ffi.ROBOT_OK
        self.error_message = b""
        self.resumed: list[str] = []
        self.destroyed: list[int] = []
        self.freed_strings: list[int] = []
        self._strings: list[Any] = []
        self.on_actions: Any = None
        self.on_episode: Any = None
        self.on_frame: Any = None
        self.on_frame_calls = 0
        self.destroy_status = 0
        self.episode_status = _ffi.ROBOT_OK
        self.episode_commands: list[tuple[str, Any]] = []
        self.started = 0
        self.running = False
        # What the model's joined lists for the operator, and what it answers.
        self.joined_commands = ["join", "get_robot_status", "set_task"]
        self.sent: list[tuple[str, Any]] = []
        self.replies: dict[str, dict[str, Any]] = {
            "get_robot_status": {"type": "robot_status", "data": {"connections": 2}}
        }
        self.command_status = _ffi.ROBOT_OK
        # The episode streams, by handle, and their episodes.
        self.streams: dict[int, FakeStream] = {}
        self.episodes: dict[int, FakeEpisode] = {}
        self.stream_maxsize: int | None = None
        self.stream_free_status = 0
        self.freed_streams: list[int] = []
        self.freed_episodes: list[int] = []
        self.freed_actions = 0
        self._kept_actions: dict[int, Any] = {}
        self._next_id = 1000

    def deliver(
        self, step: int, frames: dict[str, bytes], missing: list[str], episode_id: int = 0
    ) -> None:
        """Hand the operator's callback the actions of `step`, joined to
        `frames` (camera to pixels) and naming `missing`, as the library's
        thread does: on another thread, with every pointer borrowed."""
        raw, keep = self._joined(step, frames, missing, episode_id)
        thread = threading.Thread(target=self.on_actions, args=(ctypes.pointer(raw), None))
        thread.start()
        thread.join()
        del keep

    def _joined(
        self, step: int, frames: dict[str, bytes], missing: list[str], episode_id: int
    ) -> tuple[_ffi.ReactorOperatorActions, list[Any]]:
        """The native joined actions of `step`, and what its pointers point
        into."""
        stamp = 1_000_000 + 33_000 * step
        chunk = (ctypes.c_double * 2)(float(step), 0.5)
        names = (ctypes.c_char_p * 2)(b"j0", b"j1")
        keep: list[Any] = [chunk, names]
        native_frames = (_ffi.ReactorViewFrame * max(len(frames), 1))()
        for i, (camera, data) in enumerate(sorted(frames.items())):
            pixels = (ctypes.c_uint8 * len(data)).from_buffer_copy(data)
            keep.append(pixels)
            native_frames[i] = _ffi.ReactorViewFrame(
                camera.encode(), 1, len(data) // 4, pixels, len(data), stamp
            )
        native_missing = (ctypes.c_char_p * max(len(missing), 1))(*[m.encode() for m in missing])
        raw = _ffi.ReactorOperatorActions(
            actions=_ffi.ReactorRobotActions(
                step=step,
                capture_time_us=stamp,
                chunk=chunk,
                rows=1,
                columns=2,
                dt_ms=20.0,
                names=names,
                extra_json=b"{}",
                generate_ms=1.0,
                observation_age_ms=2.0,
                episode_id=episode_id,
            ),
            frames=native_frames if frames else None,
            frame_count=len(frames),
            missing=native_missing if missing else None,
            missing_count=len(missing),
        )
        keep += [native_frames, native_missing]
        return raw, keep

    def frame(self, track: str, data: bytes, stamp: int) -> None:
        """Hand the operator's frame callback a frame of `track`, as the
        library's frame thread does: on another thread, borrowed."""
        pixels = (ctypes.c_uint8 * len(data)).from_buffer_copy(data)
        raw = _ffi.ReactorViewFrame(track.encode(), 1, len(data) // 4, pixels, len(data), stamp)
        thread = threading.Thread(target=self.on_frame, args=(ctypes.pointer(raw), None))
        thread.start()
        thread.join()

    def reactor_operator_on_frame(self, operator: Any, callback: Any, user_data: Any) -> int:
        assert _value(operator) == 7
        self.on_frame = callback
        self.on_frame_calls += 1
        return _ffi.ROBOT_OK

    def boundary(self, boundary: dict[str, Any]) -> None:
        """Hand the operator's episode callback `boundary`, as the library's
        thread does."""
        raw = json.dumps(boundary).encode()
        thread = threading.Thread(target=self.on_episode, args=(raw, None))
        thread.start()
        thread.join()

    def started_json(self, episode_id: int, task: str | None = None) -> dict[str, Any]:
        return {
            "type": "episode_started",
            "episode_id": episode_id,
            "task": task,
            "seed": None,
            "metadata": {},
        }

    def ended_json(self, episode_id: int, result: str = "aborted") -> dict[str, Any]:
        return {
            "type": "episode_ended",
            "episode_id": episode_id,
            "result": result,
            "reason": None if result == "success" else "end_episode",
            "detail": None,
            "steps": 3,
            "duration_ms": 120.5,
        }

    def reactor_operator_on_episode(self, operator: Any, callback: Any, user_data: Any) -> int:
        assert _value(operator) == 7
        self.on_episode = callback
        return _ffi.ROBOT_OK

    def reactor_operator_start_episode(
        self, operator: Any, start_json: bytes, episode_id_out: Any, error_out: Any
    ) -> int:
        assert _value(operator) == 7
        self.episode_commands.append(("start_episode", json.loads(start_json)))
        if self.episode_status != _ffi.ROBOT_OK:
            return self._fail(error_out, self.episode_status)
        self.started += 1
        self.running = True
        episode_id_out._obj.value = self.started
        return _ffi.ROBOT_OK

    def reactor_operator_end_episode(
        self, operator: Any, end_json: bytes, ended_out: Any, error_out: Any
    ) -> int:
        assert _value(operator) == 7
        data = json.loads(end_json)
        self.episode_commands.append(("end_episode", data))
        if self.episode_status != _ffi.ROBOT_OK:
            return self._fail(error_out, self.episode_status)
        if self.running:
            self.running = False
            ended = self.ended_json(self.started, data.get("result", "aborted"))
            ended["detail"] = data.get("detail")
            self._string(ended_out, json.dumps(ended).encode())
        return _ffi.ROBOT_OK

    def reactor_operator_commands(self, operator: Any, commands_out: Any, error_out: Any) -> int:
        assert _value(operator) == 7
        sendable = [c for c in self.joined_commands if c != "join"]
        self._string(commands_out, json.dumps(sendable).encode())
        return _ffi.ROBOT_OK

    def reactor_operator_send_command(
        self, operator: Any, command: bytes, data_json: bytes, reply_out: Any, error_out: Any
    ) -> int:
        assert _value(operator) == 7
        name = command.decode()
        if self.command_status != _ffi.ROBOT_OK:
            return self._fail(error_out, self.command_status)
        if name == "join" or name not in self.joined_commands:
            role = (self.connect_config or {}).get("role", "operator")
            self.error_message = f'role "{role}" may not send "{name}"'.encode()
            return self._fail(error_out, _ffi.ROBOT_COMMAND_NOT_ALLOWED)
        self.sent.append((name, json.loads(data_json)))
        reply = self.replies.get(name)
        if reply is None:
            reply_out._obj.value = None
        else:
            self._string(reply_out, json.dumps(reply).encode())
        return _ffi.ROBOT_OK

    def reactor_operator_on_actions(self, operator: Any, callback: Any, user_data: Any) -> int:
        assert _value(operator) == 7
        self.on_actions = callback
        return _ffi.ROBOT_OK

    def _string(self, out: Any, value: bytes) -> None:
        buf = ctypes.create_string_buffer(value)
        self._strings.append(buf)
        out._obj.value = ctypes.addressof(buf)

    def _fail(self, error_out: Any, status: int) -> int:
        self._string(error_out, self.error_message)
        return status

    def reactor_robot_free_string(self, ptr: Any) -> None:
        self.freed_strings.append(_value(ptr))

    def reactor_operator_connect(
        self, config_json: bytes, operator_out: Any, error_out: Any
    ) -> int:
        self.connect_config = json.loads(config_json)
        if self.connect_status != _ffi.ROBOT_OK:
            return self._fail(error_out, self.connect_status)
        operator_out._obj.value = 7
        return _ffi.ROBOT_OK

    def reactor_operator_watch(
        self, operator: Any, names_json: bytes, watched_out: Any, error_out: Any
    ) -> int:
        assert _value(operator) == 7
        if self.watch_status != _ffi.ROBOT_OK:
            return self._fail(error_out, self.watch_status)
        wanted = set()
        for name in json.loads(names_json):
            output = f"{name}_view" if name in self.CAMERAS else name
            if output not in self.OUTPUTS:
                self.error_message = f"no camera with a view and no output {name!r}".encode()
                return self._fail(error_out, _ffi.ROBOT_UNKNOWN_TRACK)
            wanted.add(output)
        self.resumed = [o for o in self.OUTPUTS if o in wanted]
        self._string(watched_out, json.dumps(self.resumed).encode())
        return _ffi.ROBOT_OK

    def reactor_operator_destroy(self, operator: Any) -> int:
        self.destroyed.append(_value(operator))
        # As the library does: every episode stream ends.
        for stream in self.streams.values():
            self._close_stream(stream, drop_waiting=False)
        return self.destroy_status

    # -- the episode stream: the library's, so the fake only plays back what
    # a test hands it, already grouped, and calls the ready callback as the
    # library's thread does.

    def reactor_operator_episodes(
        self, operator: Any, maxsize: Any, ready: Any, user_data: Any, out: Any, error_out: Any
    ) -> int:
        assert _value(operator) == 7
        self.stream_maxsize = _value(maxsize)
        self._next_id += 1
        self.streams[self._next_id] = FakeStream(ready)
        out._obj.value = self._next_id
        return _ffi.ROBOT_OK

    def reactor_operator_episodes_next(
        self, episodes: Any, timeout_ms: Any, episode_out: Any, started_out: Any, error_out: Any
    ) -> int:
        assert _value(timeout_ms) == 0, "the binding never blocks the event loop"
        stream = self.streams[_value(episodes)]
        if stream.waiting:
            handle = stream.waiting.popleft()
            episode_out._obj.value = handle
            self._string(started_out, json.dumps(self.episodes[handle].started).encode())
            return _ffi.ROBOT_OK
        if stream.closed:
            episode_out._obj.value = None
            started_out._obj.value = None
            return _ffi.ROBOT_OK
        self.error_message = b"no episode yet"
        return self._fail(error_out, _ffi.ROBOT_PENDING)

    def reactor_operator_episodes_close(self, episodes: Any) -> None:
        self._close_stream(self.streams[_value(episodes)], drop_waiting=True)

    def reactor_operator_episodes_free(self, episodes: Any) -> int:
        self.freed_streams.append(_value(episodes))
        self._close_stream(self.streams[_value(episodes)], drop_waiting=True)
        return self.stream_free_status

    def reactor_operator_episode_next(
        self, episode: Any, timeout_ms: Any, actions_out: Any, error_out: Any
    ) -> int:
        assert _value(timeout_ms) == 0, "the binding never blocks the event loop"
        held = self.episodes[_value(episode)]
        if held.actions:
            step = held.actions.popleft()
            raw, keep = self._joined(step, {"scene": b"\x01" * 4}, [], held.started["episode_id"])
            self._kept_actions[ctypes.addressof(raw)] = (raw, keep)
            actions_out._obj.contents = raw
            return _ffi.ROBOT_OK
        if held.closed:
            return _ffi.ROBOT_OK  # actions_out stays NULL
        self.error_message = b"no actions yet"
        return self._fail(error_out, _ffi.ROBOT_PENDING)

    def reactor_operator_actions_free(self, actions: Any) -> None:
        address = ctypes.addressof(actions.contents)
        assert address in self._kept_actions, "only actions the library handed out are freed"
        del self._kept_actions[address]
        self.freed_actions += 1

    def reactor_operator_episode_ended(self, episode: Any, out: Any, error_out: Any) -> int:
        held = self.episodes[_value(episode)]
        if held.ended is None:
            out._obj.value = None
        else:
            self._string(out, json.dumps(held.ended).encode())
        return _ffi.ROBOT_OK

    def reactor_operator_episode_free(self, episode: Any) -> None:
        self.freed_episodes.append(_value(episode))

    def _close_stream(self, stream: FakeStream, drop_waiting: bool) -> None:
        if drop_waiting:
            stream.waiting.clear()
        for handle in stream.handles:
            self.episodes[handle].closed = True
        stream.closed = True
        self._wake(stream)

    def _wake(self, stream: FakeStream) -> None:
        # The library calls the ready callback on its own thread.
        thread = threading.Thread(target=stream.ready, args=(None,))
        thread.start()
        thread.join()

    def start(self, episode_id: int, task: str | None = None) -> None:
        """Hand every open stream the start of episode `episode_id`."""
        for stream in self.streams.values():
            if stream.closed:
                continue
            self._next_id += 1
            self.episodes[self._next_id] = FakeEpisode(self.started_json(episode_id, task))
            stream.handles.append(self._next_id)
            stream.waiting.append(self._next_id)
            self._wake(stream)

    def give(self, episode_id: int, *steps: int) -> None:
        """Give episode `episode_id` of every stream the actions of `steps`."""
        for stream in self.streams.values():
            for handle in stream.handles:
                held = self.episodes[handle]
                if held.started["episode_id"] == episode_id and not held.closed:
                    held.actions.extend(steps)
                    self._wake(stream)

    def finish(self, episode_id: int, result: str | None = None) -> None:
        """Close episode `episode_id` of every stream: with its end when
        `result` is given, else with none."""
        for stream in self.streams.values():
            for handle in stream.handles:
                held = self.episodes[handle]
                if held.started["episode_id"] == episode_id and not held.closed:
                    held.closed = True
                    if result is not None:
                        held.ended = self.ended_json(episode_id, result)
                    self._wake(stream)


class FakeStream:
    """An episode stream of the fake: its ready callback, and its episodes."""

    def __init__(self, ready: Any) -> None:
        self.ready = ready
        self.handles: list[int] = []
        self.waiting: collections.deque[int] = collections.deque()
        self.closed = False


class FakeEpisode:
    """An episode of a fake stream: its start, its actions, how it ended."""

    def __init__(self, started: dict[str, Any]) -> None:
        self.started = started
        self.actions: collections.deque[int] = collections.deque()
        self.ended: dict[str, Any] | None = None
        self.closed = False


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
