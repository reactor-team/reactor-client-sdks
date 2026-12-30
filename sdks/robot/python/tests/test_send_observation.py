"""`Robot.send_observation`, and the future of actions it shares with `send`,
against a faked `libreactor_robot`.

The fake implements the part of the robot's C ABI a connect, a capture and a
send go through, and delivers actions from a thread of its own through the
real ctypes callbacks, as the library does: each to `on_actions`, and each
capture's outcome to the `on_done` it was sent with, settled as the native
`PendingActions` settles it. The real library is exercised by the streamed
e2e.
"""

from __future__ import annotations

import asyncio
import concurrent.futures
import ctypes
import gc
import json
import threading
import weakref
from typing import Any

import numpy as np
import pytest

import reactor_robot
from reactor_robot import (
    Actions,
    CaptureFailedError,
    CaptureOtherEpisodeError,
    CaptureSkippedError,
    InvalidArgumentError,
    NotConnectedError,
    Robot,
    UnknownCameraError,
    _ffi,
)


def _value(arg: Any) -> Any:
    return arg.value if hasattr(arg, "value") else arg


class FakeRobotLib:
    def __init__(self) -> None:
        self.now = 1_000
        self.captures: dict[int, dict[str, Any]] = {}
        self.sent: list[dict[str, Any]] = []
        self.freed_captures: list[int] = []
        self.published = {"scene", "wrist"}
        self.callback: Any = None
        # The captures sent with an on_done still to call: stamp, on_done,
        # user_data.
        self.waiting: list[tuple[int, Any, int]] = []
        self._next = 100
        self._strings: list[Any] = []

    def _fail(self, error_out: Any, status: int, message: bytes = b"refused") -> int:
        buf = ctypes.create_string_buffer(message)
        self._strings.append(buf)
        error_out._obj.value = ctypes.addressof(buf)
        return status

    def reactor_robot_free_string(self, ptr: Any) -> None:
        pass

    def reactor_robot_connect(self, config_json: bytes, connect_out: Any, error_out: Any) -> int:
        connect_out._obj.value = 7
        return _ffi.ROBOT_OK

    def reactor_robot_connect_wait(self, connect, timeout_ms, robot_out, error_out) -> int:
        robot_out._obj.value = 42
        return _ffi.ROBOT_OK

    def reactor_robot_connect_cancel(self, connect: Any) -> None:
        pass

    def reactor_robot_connect_free(self, connect: Any) -> None:
        pass

    def reactor_robot_on_actions(self, robot, callback, user_data) -> int:
        self.callback = callback
        return _ffi.ROBOT_OK

    def reactor_robot_on_hold(self, robot, callback, user_data) -> int:
        return _ffi.ROBOT_OK

    def reactor_robot_on_connection(self, robot, callback, user_data) -> int:
        return _ffi.ROBOT_OK

    def reactor_robot_destroy(self, robot: Any) -> int:
        return 0

    def reactor_robot_clock_now_us(self) -> int:
        self.now += 10
        return self.now

    def reactor_robot_capture_begin(self, robot: Any) -> int:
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
        if n != w * h * 3 or track.decode() in cap["frames"]:
            return self._fail(error_out, _ffi.ROBOT_INVALID_ARGUMENT)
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
        if any(track not in self.published for track in cap["frames"]):
            return self._fail(error_out, _ffi.ROBOT_UNKNOWN_CAMERA)
        self.sent.append(cap)
        return _ffi.ROBOT_OK

    def reactor_robot_send_pending(self, robot, capture, on_done, user_data, error_out) -> int:
        stamp = self.captures[_value(capture)]["stamp"]
        status = self.reactor_robot_send(robot, capture, error_out)
        if status == _ffi.ROBOT_OK and on_done:
            self.waiting.append((stamp, on_done, _value(user_data)))
        return status

    def _settle(self, stamp: int, outcome: _ffi.ReactorPendingOutcome) -> None:
        """Hand `outcome` to every capture stamped `stamp`, and tell each
        older one it was skipped, as the native wait does."""
        settled = [w for w in self.waiting if w[0] <= stamp]
        self.waiting = [w for w in self.waiting if w[0] > stamp]
        for at, on_done, user_data in settled:
            if at == stamp:
                raw = outcome
            else:
                raw = _ffi.ReactorPendingOutcome(
                    capture_time_us=at,
                    outcome=_ffi.PENDING_SKIPPED,
                    answered_capture_time_us=stamp,
                    message=b"skipped",
                )
            raw.capture_time_us = at
            on_done(ctypes.pointer(raw), user_data)

    @staticmethod
    def _on_sdk_thread(run: Any) -> None:
        thread = threading.Thread(target=run, name="fake-sdk-thread")
        thread.start()
        thread.join()

    def deliver(self, step: int, stamp: int) -> None:
        """Hand the actions of step `step`, answering capture `stamp`, to the
        callbacks from another thread, and wait for them to return."""

        def run() -> None:
            values = (ctypes.c_double * 2)(float(step), 0.5)
            raw = _ffi.ReactorRobotActions(
                step=step,
                capture_time_us=stamp,
                chunk=values,
                rows=1,
                columns=2,
                dt_ms=20.0,
                names=None,
                extra_json=b"{}",
                generate_ms=3.5,
                observation_age_ms=7.25,
                episode_id=0,
            )
            self._settle(
                stamp,
                _ffi.ReactorPendingOutcome(
                    outcome=_ffi.PENDING_ACTIONS,
                    actions=ctypes.pointer(raw),
                    answered_capture_time_us=stamp,
                    message=b"",
                ),
            )
            self.callback(ctypes.pointer(raw), None)

        self._on_sdk_thread(run)

    def fail(self, step: int, stamp: int, reason: str) -> None:
        """Answer capture `stamp` with `actions_failed`, as the library hands
        it on."""
        outcome = _ffi.ReactorPendingOutcome(
            outcome=_ffi.PENDING_FAILED, step=step, message=reason.encode()
        )
        self._on_sdk_thread(lambda: self._settle(stamp, outcome))

    def no_actions(self, stamp: int) -> None:
        """Answer capture `stamp` with a step that worked and has no actions."""
        outcome = _ffi.ReactorPendingOutcome(
            outcome=_ffi.PENDING_NO_ACTIONS, message=b"ended with no actions"
        )
        self._on_sdk_thread(lambda: self._settle(stamp, outcome))

    def other_episode(self, stamp: int, episode_id: int) -> None:
        """Answer capture `stamp` with a chunk of another episode."""
        outcome = _ffi.ReactorPendingOutcome(
            outcome=_ffi.PENDING_OTHER_EPISODE, episode_id=episode_id, message=b"dropped"
        )
        self._on_sdk_thread(lambda: self._settle(stamp, outcome))

    def disconnect(self) -> None:
        """End every capture still waiting, as a lost session does."""

        def run() -> None:
            waiting, self.waiting = self.waiting, []
            for at, on_done, user_data in waiting:
                raw = _ffi.ReactorPendingOutcome(
                    capture_time_us=at,
                    outcome=_ffi.PENDING_DISCONNECTED,
                    message=b"the robot disconnected before the capture got actions",
                )
                on_done(ctypes.pointer(raw), user_data)

        self._on_sdk_thread(run)


@pytest.fixture
def lib(monkeypatch: pytest.MonkeyPatch) -> FakeRobotLib:
    fake = FakeRobotLib()

    def unused(*_args: Any) -> int:
        raise AssertionError("not part of a send")

    # The binding refuses a library without the whole robot ABI.
    for name in _ffi.ROBOT_FUNCTIONS:
        if not hasattr(fake, name):
            setattr(fake, name, unused)
    monkeypatch.setattr(_ffi, "get_robot_lib", lambda: fake)
    return fake


@pytest.fixture
def robot(lib: FakeRobotLib) -> Robot:
    return Robot("robot-echo", local=True, api_url="http://localhost:8080").connect().result(5)


def _image(value: int) -> np.ndarray:
    return np.full((2, 3, 3), value, dtype=np.uint8)


class TestSendObservation:
    def test_sends_what_capture_and_send_would_under_one_stamp(
        self, lib: FakeRobotLib, robot: Robot
    ) -> None:
        robot.send_observation({"scene": _image(1), "wrist": _image(2)}, {"q": [0.5]})
        with robot.capture() as cap:
            cap.frame("scene", _image(1))
            cap.frame("wrist", _image(2))
            cap.state({"q": [0.5]})
            robot.send(cap)

        shortcut, manual = lib.sent
        stamp = shortcut["stamp"]
        assert {f[3] for f in shortcut["frames"].values()} == {stamp}
        assert manual["stamp"] > stamp
        for sent in (shortcut, manual):
            sent.pop("stamp")
            sent["frames"] = {k: v[:3] for k, v in sent["frames"].items()}
        assert shortcut == manual

    def test_frames_or_state_alone(self, lib: FakeRobotLib, robot: Robot) -> None:
        robot.send_observation(state={"q": [1.0]})
        robot.send_observation({"scene": _image(3)})
        only_state, only_frames = lib.sent
        assert (only_state["frames"], only_state["state"]) == ({}, {"q": [1.0]})
        assert list(only_frames["frames"]) == ["scene"] and "state" not in only_frames

    def test_result_blocks_until_the_actions_of_that_capture(
        self, lib: FakeRobotLib, robot: Robot
    ) -> None:
        pending = robot.send_observation({"scene": _image(0)}, {"q": [0.0]})
        stamp = lib.sent[0]["stamp"]
        with pytest.raises(concurrent.futures.TimeoutError):
            pending.result(timeout=0.01)

        threading.Timer(0.05, lib.deliver, args=(4, stamp)).start()
        actions = pending.result(timeout=5)
        assert isinstance(actions, Actions)
        assert (actions.step, actions.capture_time_us) == (4, stamp)
        assert pending.done()

    def test_the_actions_also_reach_on_actions(self, lib: FakeRobotLib, robot: Robot) -> None:
        seen: list[Actions] = []
        robot.on_actions(seen.append)
        pending = robot.send_observation(state={"q": [0.0]})
        lib.deliver(0, lib.sent[0]["stamp"])
        assert robot.dispatch() == 1
        assert seen == [pending.result(timeout=0)]

    async def test_awaited_from_async_code(self, lib: FakeRobotLib, robot: Robot) -> None:
        pending = robot.send_observation(state={"q": [0.0]})
        stamp = lib.sent[0]["stamp"]
        asyncio.get_running_loop().call_later(0.02, lib.deliver, 1, stamp)
        actions = await asyncio.wait_for(pending, 5)
        assert actions.capture_time_us == stamp

    def test_an_older_capture_is_told_it_was_skipped(self, lib: FakeRobotLib, robot: Robot) -> None:
        older = robot.send_observation(state={"q": [0.0]})
        newer = robot.send_observation(state={"q": [1.0]})
        later = robot.send_observation(state={"q": [2.0]})
        first, second, _ = (s["stamp"] for s in lib.sent)
        lib.deliver(0, second)
        with pytest.raises(CaptureSkippedError) as skipped:
            older.result(timeout=0)
        assert (skipped.value.capture_time_us, skipped.value.answered_capture_time_us) == (
            first,
            second,
        )
        # One `except RobotError` covers it.
        assert isinstance(skipped.value, reactor_robot.RobotError)
        assert newer.result(timeout=0).capture_time_us == second
        assert not later.done()

    def test_only_the_first_answer_counts(self, lib: FakeRobotLib, robot: Robot) -> None:
        pending = robot.send_observation(state={"q": [0.0]})
        stamp = lib.sent[0]["stamp"]
        lib.deliver(0, stamp)
        lib.deliver(1, stamp)
        assert pending.result(timeout=0).step == 0

    def test_close_ends_the_wait(self, lib: FakeRobotLib, robot: Robot) -> None:
        pending = robot.send_observation(state={"q": [0.0]})
        robot.close()
        with pytest.raises(NotConnectedError):
            pending.result(timeout=0)

    def test_a_cancelled_or_dropped_future_is_not_kept_for_its_outcome(
        self, lib: FakeRobotLib, robot: Robot
    ) -> None:
        pending = robot.send_observation(state={"q": [0.0]})
        assert pending.cancel()
        dropped = weakref.ref(robot.send_observation(state={"q": [1.0]}))
        gc.collect()
        assert dropped() is None
        kept = robot.send_observation(state={"q": [2.0]})
        lib.deliver(0, lib.sent[2]["stamp"])
        assert kept.result(timeout=0).step == 0
        assert pending.cancelled()
        assert robot._waiting == {}

    def test_a_failed_step_fails_the_future_with_why(self, lib: FakeRobotLib, robot: Robot) -> None:
        pending = robot.send_observation(state={"q": [0.0]})
        stamp = lib.sent[0]["stamp"]
        lib.fail(5, stamp, "boom")
        with pytest.raises(CaptureFailedError) as failed:
            pending.result(timeout=0)
        assert (failed.value.step, failed.value.capture_time_us, failed.value.reason) == (
            5,
            stamp,
            "boom",
        )

    def test_a_step_that_worked_without_actions_gives_none(
        self, lib: FakeRobotLib, robot: Robot
    ) -> None:
        seen: list[Actions] = []
        robot.on_actions(seen.append)
        older = robot.send_observation(state={"q": [0.0]})
        pending = robot.send_observation(state={"q": [0.0]})
        lib.no_actions(lib.sent[1]["stamp"])
        assert pending.result(timeout=0) is None
        assert pending.done() and not pending.cancelled()
        with pytest.raises(CaptureSkippedError):
            older.result(timeout=0)
        # Nothing to play: the callback hears of actions only.
        assert robot.dispatch() == 0 and seen == []

    def test_a_chunk_of_another_episode_fails_the_future(
        self, lib: FakeRobotLib, robot: Robot
    ) -> None:
        pending = robot.send_observation(state={"q": [0.0]})
        stamp = lib.sent[0]["stamp"]
        lib.other_episode(stamp, 7)
        with pytest.raises(CaptureOtherEpisodeError) as other:
            pending.result(timeout=0)
        assert (other.value.capture_time_us, other.value.episode_id) == (stamp, 7)

    def test_a_lost_session_fails_the_future_without_a_later_answer(
        self, lib: FakeRobotLib, robot: Robot
    ) -> None:
        pending = robot.send_observation(state={"q": [0.0]})
        lib.disconnect()
        with pytest.raises(NotConnectedError):
            pending.result(timeout=0)

    def test_a_refused_frame_or_state_sends_nothing_and_releases_the_capture(
        self, lib: FakeRobotLib, robot: Robot
    ) -> None:
        with pytest.raises(InvalidArgumentError):
            robot.send_observation(state=[1, 2])  # type: ignore[arg-type]
        with pytest.raises(ValueError):
            robot.send_observation({"scene": b"\x00" * 12})
        assert lib.sent == []
        assert len(lib.freed_captures) == 2
        assert lib.captures == {}
        assert robot._waiting == {}

    def test_a_refused_send_raises_and_leaves_nothing_waiting(
        self, lib: FakeRobotLib, robot: Robot
    ) -> None:
        with pytest.raises(UnknownCameraError):
            robot.send_observation({"top": _image(0)})
        assert robot._waiting == {}

    def test_send_returns_the_same_kind_of_future(self, lib: FakeRobotLib, robot: Robot) -> None:
        with robot.capture() as cap:
            cap.state({"q": [0.0]})
            pending = robot.send(cap)
        lib.deliver(2, cap.capture_time_us)
        assert pending.result(timeout=5).step == 2
