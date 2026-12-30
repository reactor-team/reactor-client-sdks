"""`reactor_robot` against a faked `libreactor_robot`.

The fake, in `conftest.py`, implements the robot's C ABI over plain Python
data: it copies frames and state as the library does, and delivers actions
from a thread of its own through the real ctypes callback and
`ReactorRobotActions` struct, so what the binding reads out of them is what it
would read from the library.

The tests at the end run against the real library and skip without a build.
"""

from __future__ import annotations

import asyncio
import concurrent.futures
import ctypes
import json
import os
import signal
import threading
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
    _ffi,
)

from .conftest import FakeRobotLib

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
    def test_by_default_only_the_newest_chunk_waits_for_dispatch(
        self, lib: FakeRobotLib, robot: Robot
    ) -> None:
        seen: list[int] = []
        robot.on_actions(lambda a: seen.append(a.step))
        for step in range(3):
            lib.deliver(step, step + 1, [[0.0]])

        assert robot.dispatch() == 1
        assert seen == [2], "after a stall the robot acts on the newest chunk only"
        assert robot.dropped_actions == 2

    def test_with_maxsize_the_newest_chunks_wait_and_the_oldest_are_dropped(
        self, lib: FakeRobotLib, robot: Robot
    ) -> None:
        seen: list[int] = []
        robot.on_actions(lambda a: seen.append(a.step), maxsize=2)
        for step in range(5):
            lib.deliver(step, step + 1, [[0.0]])

        assert robot.dispatch() == 2
        assert seen == [3, 4]
        assert robot.dropped_actions == 3

    def test_maxsize_none_keeps_every_chunk(self, lib: FakeRobotLib, robot: Robot) -> None:
        seen: list[int] = []
        robot.on_actions(lambda a: seen.append(a.step), maxsize=None)
        for step in range(4):
            lib.deliver(step, step + 1, [[0.0]])

        assert robot.dispatch() == 4
        assert seen == [0, 1, 2, 3]
        assert robot.dropped_actions == 0

    def test_a_maxsize_that_cannot_be_is_refused(self, robot: Robot) -> None:
        with pytest.raises(ValueError, match="maxsize"):
            robot.on_actions(print, maxsize=0)
        with pytest.raises(TypeError, match="maxsize"):
            robot.on_actions(print, maxsize=1.5)  # type: ignore[arg-type]

    def test_without_a_loop_actions_run_on_the_thread_that_dispatches(
        self, lib: FakeRobotLib, robot: Robot
    ) -> None:
        seen: list[tuple[Actions, str]] = []
        robot.on_actions(lambda a: seen.append((a, threading.current_thread().name)), maxsize=None)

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
        robot.on_actions(seen.append, maxsize=None)
        lib.deliver(0, 1, [[0.0]], episode_id=3)
        lib.deliver(1, 2, [[0.0]], episode_id=0)

        assert robot.dispatch() == 2
        assert [a.episode_id for a in seen] == [3, None]

    def test_capture_to_action_ms_is_carried_when_sent_and_none_when_not(
        self, lib: FakeRobotLib, robot: Robot
    ) -> None:
        seen: list[Actions] = []
        robot.on_actions(seen.append, maxsize=None)
        lib.deliver(0, 1, [[0.0]], capture_to_action_ms=47.9)
        lib.deliver(1, 2, [[0.0]])

        assert robot.dispatch() == 2
        assert [a.capture_to_action_ms for a in seen] == [47.9, None]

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

        robot.on_actions(on_actions, maxsize=None)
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

        robot.on_actions(on_actions, maxsize=None)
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

    def test_a_row_the_callback_raised_on_is_reported_to_the_library_as_not_played(
        self, lib: FakeRobotLib, robot: Robot
    ) -> None:
        def play(row: ActionRow) -> None:
            if row.index == 1:
                raise ValueError("arm fault")

        robot.execute(play)
        # The library counts a row whose callback answers anything but
        # ROW_PLAYED as failed, and leaves it out of the executed report.
        assert lib.play(4, 0, [0.0]) == _ffi.ROW_PLAYED
        assert lib.play(4, 1, [0.0]) != _ffi.ROW_PLAYED

    def test_a_row_that_raised_halts_only_when_asked_to(
        self, lib: FakeRobotLib, robot: Robot, caplog: pytest.LogCaptureFixture
    ) -> None:
        def play(row: ActionRow) -> None:
            raise ValueError("joint 3 is out of range")

        robot.execute(play)
        assert lib.play(0, 0, [0.0]) != _ffi.ROW_PLAYED
        assert not robot.halted and lib.halts == []

        robot.execute(on_error="halt")(play)
        assert lib.play(0, 1, [0.0]) != _ffi.ROW_PLAYED
        assert robot.halted
        detail = b"the execute callback raised ValueError: joint 3 is out of range"
        assert lib.halts == [("halt", detail, 0)], "it never waits for its own row"
        assert caplog.text.count("joint 3 is out of range") >= 2

    @pytest.mark.parametrize("error", [SystemExit(1), KeyboardInterrupt()])
    def test_a_row_that_exits_is_not_played_either(
        self, lib: FakeRobotLib, robot: Robot, error: BaseException
    ) -> None:
        def play(row: ActionRow) -> None:
            raise error

        robot.execute(play, on_error="halt")
        assert lib.play(0, 0, [0.0]) != _ffi.ROW_PLAYED
        assert lib.halted

    def test_an_error_that_cannot_be_printed_halts_all_the_same(
        self, lib: FakeRobotLib, robot: Robot
    ) -> None:
        class Mute(Exception):
            def __str__(self) -> str:
                raise RuntimeError("no text")

        def play(row: ActionRow) -> None:
            raise Mute

        robot.execute(play, on_error="halt")
        assert lib.play(0, 0, [0.0]) != _ffi.ROW_PLAYED
        assert lib.halts == [("halt", b"the execute callback raised", 0)]

    def test_execute_refuses_an_on_error_it_does_not_know(self, robot: Robot) -> None:
        with pytest.raises(ValueError, match="on_error"):
            robot.execute(lambda row: None, on_error="stop")  # type: ignore[arg-type]

    def test_a_halt_waits_only_as_long_as_asked(self, lib: FakeRobotLib, robot: Robot) -> None:
        lib.quiet = lambda timeout_ms: timeout_ms != 0
        assert robot.halt() is False
        assert robot.halt("operator", timeout=0.0015) is True
        assert robot.halt(timeout=None) is True
        assert robot.halt(timeout=float("inf")) is True
        # Each halts at once, before it waits; the first says why.
        assert [h[2] for h in lib.halts] == [0, 0, 2, 0, -1, 0, 365 * 24 * 3600 * 1000]
        assert {h[1] for h in lib.halts} == {None}
        assert robot.halted

    def test_a_wrong_argument_never_keeps_the_robot_moving(
        self, lib: FakeRobotLib, robot: Robot
    ) -> None:
        lib.quiet = lambda timeout_ms: False
        with pytest.raises(TypeError):
            robot.halt(ValueError("a\0b \ud800"), timeout="soon")  # type: ignore[arg-type]
        assert lib.halts == [("halt", b"ab ?", 0)]
        robot.halt(timeout=float("nan"))
        assert robot.halted

    def test_a_halt_outlives_the_connection_until_the_resume(self, lib: FakeRobotLib) -> None:
        robot = Robot("robot-echo", local=True)
        assert not robot.halted
        assert robot.halt("not yet") is True
        assert robot.halted and lib.halts == []
        robot.execute(lambda row: None)
        robot.connect().result(5)
        assert lib.halted, "halted before the callback was given"
        assert {h[1] for h in lib.halts} == {b"not yet"}

        robot.close()
        assert robot.halted
        lib.halted = False
        robot.connect().result(5)
        assert lib.halted
        robot.resume()
        assert not robot.halted and not lib.halted
        robot.close()
        robot.connect().result(5)
        assert not lib.halted
        robot.close()
        robot.resume()

    def test_a_halt_during_a_resume_wins(self, lib: FakeRobotLib, robot: Robot) -> None:
        robot.halt("first")
        lib.before_resume = lambda: robot.halt("second")
        robot.resume()
        assert robot.halted
        assert [h[:2] for h in lib.halts] == [
            ("halt", b"first"),
            ("halt", b"second"),
            ("resume",),
            ("halt", b"second"),
        ]

    def test_a_library_without_the_halt_says_so(self, robot: Robot) -> None:
        class Older:
            """A library from before the halt."""

        robot._lib = Older()
        for call in (robot.halt, robot.resume):
            with pytest.raises(RobotError, match="newer libreactor_robot"):
                call()
        with pytest.raises(RobotError, match="newer libreactor_robot"):
            robot.execute(lambda row: None, on_error="halt")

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

    def test_episode_boundaries_reach_the_callback_in_order_once_set(
        self, lib: FakeRobotLib, robot: Robot
    ) -> None:
        heard: list[Any] = []
        robot.on_episode(heard.append)
        lib.boundary(
            {
                "type": "episode_started",
                "episode_id": 3,
                "task": "pick",
                "seed": 7,
                "metadata": {"scenario": "slide"},
            }
        )
        lib.boundary(
            {
                "type": "episode_ended",
                "episode_id": 3,
                "result": "aborted",
                "reason": "end_episode",
                "detail": None,
                "steps": 12,
                "duration_ms": 800.0,
            }
        )
        assert heard == [
            reactor_robot.Episode(id=3, task="pick", seed=7, metadata={"scenario": "slide"}),
            reactor_robot.EpisodeEnded(
                id=3,
                result="aborted",
                reason="end_episode",
                detail=None,
                steps=12,
                duration_ms=800.0,
            ),
        ]
        robot.on_episode(None)
        lib.boundary({"type": "episode_started", "episode_id": 4, "metadata": {}})
        assert len(heard) == 2

    def test_on_episode_works_as_a_decorator_and_refuses_what_is_not_callable(
        self, robot: Robot
    ) -> None:
        @robot.on_episode
        def boundary(b: Any) -> None:
            pass

        assert callable(boundary)
        with pytest.raises(TypeError, match="callable"):
            robot.on_episode(3)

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


class TestNoLockAcrossTheNetwork:
    """A call that waits on the network holds no lock of the robot, so stop()
    and the robot's other calls never wait for it."""

    def test_stop_returns_at_once_from_another_thread_while_end_episode_waits(
        self, lib: FakeRobotLib, robot: Robot
    ) -> None:
        lib.end_gate = threading.Event()
        ending = robot.end_episode(1)
        assert lib.ending.wait(5), "end_episode is in the library"
        stopped = threading.Event()

        def stop() -> None:
            robot.stop()
            stopped.set()

        threading.Thread(target=stop).start()
        # end_episode still waits: stop() did not wait for it.
        assert stopped.wait(5)
        assert lib.stops == 1
        assert not ending.done()
        # The robot's other calls go on too.
        robot.send_observation(state={"q": [0.0]})
        lib.end_gate.set()
        assert ending.result(5) is False

    def test_stop_from_a_signal_handler_returns_while_end_episode_waits(
        self, lib: FakeRobotLib, robot: Robot
    ) -> None:
        lib.end_gate = threading.Event()
        previous = signal.signal(signal.SIGUSR1, lambda *_: robot.stop())
        try:
            ending = robot.end_episode(1)
            assert lib.ending.wait(5)
            # The handler runs on this thread, before kill() returns to Python.
            os.kill(os.getpid(), signal.SIGUSR1)
            assert lib.stops == 1
        finally:
            signal.signal(signal.SIGUSR1, previous)
            lib.end_gate.set()
        assert ending.result(5) is False

    def test_stop_never_waits_for_the_robots_lock(self, lib: FakeRobotLib, robot: Robot) -> None:
        # A signal handler interrupts its thread anywhere, even while that
        # thread holds the robot's lock: stop() must not take it.
        with robot._lock:
            robot.stop()
        assert lib.stops == 1

    def test_close_while_a_call_holds_the_robot_releases_it_once_the_call_returns(
        self, lib: FakeRobotLib, robot: Robot
    ) -> None:
        lib.end_gate = threading.Event()
        ending = robot.end_episode(1)
        assert lib.ending.wait(5)
        robot.close()
        # The library still uses the robot: it is not destroyed under it.
        assert lib.destroyed == []
        lib.end_gate.set()
        assert ending.result(5) is False
        # The call that gave the robot back last released it, on a thread of
        # its own: once that thread ends, the robot is destroyed.
        for thread in threading.enumerate():
            if thread.name == "reactor-robot-close":
                thread.join(5)
        assert lib.destroyed == [42]

    def test_the_episode_calls_return_futures(self, lib: FakeRobotLib, robot: Robot) -> None:
        episode = robot.start_episode()
        for future in (
            robot.end_episode(episode),
            robot.episode_steps(episode),
            robot.run_episode(episode),
            robot.run_episodes(None, 1),
        ):
            assert isinstance(future, reactor_robot.RobotFuture)
            future.result(5)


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
        assert robot.end_episode(ep).result(5) is False

    def test_a_robot_says_how_its_episode_turned_out(self, lib: FakeRobotLib, robot: Robot) -> None:
        episode = robot.start_episode()
        assert robot.end_episode(episode, "failure", "dropped the cube").result(5) is True
        robot.start_episode()
        robot.end_episode(2, detail="lost the arm", aborted=True).result(5)
        robot.start_episode()
        robot.end_episode(3, "aborted", aborted=True).result(5)
        assert [call for call in lib.episode_calls if call[0] == "end"] == [
            ("end", (1, {"result": "failure", "detail": "dropped the cube"})),
            ("end", (2, {"result": "aborted", "detail": "lost the arm"})),
            ("end", (3, {"result": "aborted"})),
        ]

    def test_an_episode_ended_in_its_block_is_not_ended_again(
        self, lib: FakeRobotLib, robot: Robot
    ) -> None:
        with robot.episode() as ep:
            assert ep.end("success").result(5) is True
        # Leaving the block asks once more, and the library sends nothing for
        # an episode that no longer runs.
        assert lib.episode_calls[1:] == [("end", (1, {"result": "success"})), ("end", (1, 0))]

    def test_leaving_the_block_waits_for_an_end_nobody_waited_for(
        self, lib: FakeRobotLib, robot: Robot
    ) -> None:
        lib.end_gate = threading.Event()
        left = threading.Event()

        def block() -> None:
            with robot.episode() as ep:
                ep.end("success")
                assert lib.ending.wait(5)
            left.set()

        thread = threading.Thread(target=block)
        thread.start()
        assert lib.ending.wait(5)
        assert not left.wait(0.1)
        # The block's own end did not overtake the success on its way.
        assert len(lib.episode_calls) == 2
        lib.end_gate.set()
        thread.join(5)
        assert left.is_set()
        assert lib.episode_calls[1:] == [("end", (1, {"result": "success"})), ("end", (1, 0))]

    @pytest.mark.parametrize(
        ("args", "aborted", "message"),
        [
            (("won",), False, "must be success, failure or aborted"),
            (("success",), True, "contradicts"),
            (("failure", 3), False, "detail must be a string"),
        ],
    )
    def test_a_result_the_model_does_not_know_is_refused_at_once(
        self, lib: FakeRobotLib, robot: Robot, args: Any, aborted: bool, message: str
    ) -> None:
        robot.start_episode()
        with pytest.raises(InvalidArgumentError, match=message):
            robot.end_episode(1, *args, aborted=aborted)
        assert len(lib.episode_calls) == 1 and lib.running_episode == 1

    def test_a_library_that_takes_no_result_says_so_and_still_ends_episodes(
        self, lib: FakeRobotLib, robot: Robot, monkeypatch: pytest.MonkeyPatch
    ) -> None:
        monkeypatch.delattr(FakeRobotLib, "reactor_robot_end_episode_with")
        episode = robot.start_episode()
        with pytest.raises(RobotError, match="newer libreactor_robot"):
            episode.end("success")
        assert episode.end().result(5) is True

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
        with pytest.raises(RobotError, match="newer libreactor_robot"):
            robot.start_episode()
        with pytest.raises(RobotError, match="newer libreactor_robot"):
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


def _started(episode_id: int) -> dict[str, Any]:
    return {"type": "episode_started", "episode_id": episode_id, "metadata": {}}


def _ended(episode_id: int, reason: str = "end_episode") -> dict[str, Any]:
    return {
        "type": "episode_ended",
        "episode_id": episode_id,
        "result": "aborted",
        "reason": reason,
        "detail": None,
        "steps": 1,
        "duration_ms": 1.0,
    }


class TestChunksLeftOver:
    """A chunk that waited for its callback never runs once its episode is
    over: it would move the robot for an attempt that is done."""

    @pytest.fixture
    def seen(self, robot: Robot) -> list[tuple[int, int | None]]:
        seen: list[tuple[int, int | None]] = []
        robot.on_actions(lambda a: seen.append((a.step, a.episode_id)), maxsize=None)
        return seen

    def test_a_chunk_left_waiting_does_not_run_in_the_next_episode(
        self, lib: FakeRobotLib, robot: Robot, seen: list[tuple[int, int | None]]
    ) -> None:
        with robot.episode(task="pick the cup"):
            lib.deliver(0, 1, [[0.0]], episode_id=1)
        with robot.episode(task="open the drawer"):
            lib.deliver(1, 2, [[0.0]], episode_id=2)
            assert robot.dispatch() == 1
        assert seen == [(1, 2)]
        assert robot.dropped_actions == 0, "no newer chunk replaced it"

    def test_no_chunk_runs_once_end_episode_finished(
        self, lib: FakeRobotLib, robot: Robot, seen: list[tuple[int, int | None]]
    ) -> None:
        episode = robot.start_episode()
        lib.deliver(0, 1, [[0.0]], episode_id=1)
        assert robot.end_episode(episode).result(5) is True
        # On its way as the episode ended: queued after it.
        lib.deliver(1, 2, [[0.0]], episode_id=1)
        assert robot.dispatch() == 0
        assert seen == []

    def test_an_episode_another_client_ends_leaves_no_chunk_to_run(
        self, lib: FakeRobotLib, robot: Robot, seen: list[tuple[int, int | None]]
    ) -> None:
        lib.boundary(_started(1))
        lib.deliver(0, 1, [[0.0]], episode_id=1)
        lib.boundary(_ended(1))
        assert robot.dispatch() == 0
        lib.boundary(_started(2))
        lib.deliver(1, 2, [[0.0]], episode_id=2)
        assert robot.dispatch() == 1
        assert seen == [(1, 2)]

    def test_the_last_chunk_of_the_models_own_step_limit_runs_until_the_next_episode(
        self, lib: FakeRobotLib, robot: Robot, seen: list[tuple[int, int | None]]
    ) -> None:
        # The model sends its last chunk and the end back to back.
        lib.boundary(_started(1))
        lib.deliver(0, 1, [[0.0]], episode_id=1)
        lib.boundary(_ended(1, "max_episode_steps"))
        assert robot.dispatch() == 1
        lib.deliver(1, 2, [[0.0]], episode_id=1)
        lib.boundary(_started(2))
        assert robot.dispatch() == 0
        assert seen == [(0, 1)]

    def test_chunks_of_a_model_without_episodes_always_run(
        self, lib: FakeRobotLib, robot: Robot, seen: list[tuple[int, int | None]]
    ) -> None:
        lib.boundary(_started(1))
        lib.deliver(0, 1, [[0.0]])
        lib.boundary(_ended(1))
        assert robot.dispatch() == 1
        assert seen == [(0, None)]

    def test_ending_an_episode_that_never_ran_holds_back_no_chunk(
        self, lib: FakeRobotLib, robot: Robot, seen: list[tuple[int, int | None]]
    ) -> None:
        robot.start_episode()
        assert robot.end_episode(9).result(5) is False
        lib.deliver(0, 1, [[0.0]], episode_id=1)
        assert robot.dispatch() == 1

    def test_dispatch_goes_on_waiting_past_a_chunk_left_over(
        self, lib: FakeRobotLib, robot: Robot, seen: list[tuple[int, int | None]]
    ) -> None:
        lib.boundary(_started(1))
        lib.deliver(0, 1, [[0.0]], episode_id=1)
        lib.boundary(_started(2))
        timer = threading.Timer(0.05, lib.deliver, (1, 2, [[0.0]]), {"episode_id": 2})
        timer.start()
        assert robot.dispatch(timeout=5) == 1
        timer.join()
        assert seen == [(1, 2)]

    def test_a_new_session_numbers_its_episodes_from_one_again(
        self, lib: FakeRobotLib, robot: Robot, seen: list[tuple[int, int | None]]
    ) -> None:
        lib.boundary(_started(4))
        lib.deliver(0, 1, [[0.0]], episode_id=4)
        lib.boundary(_ended(4))
        lib.connection(b"disconnected", 0, b"sess_1", None)
        # Already running as the robot joined: it never hears it start.
        lib.deliver(1, 2, [[0.0]], episode_id=1)
        assert robot.dispatch() == 1
        assert seen == [(1, 1)], "the one left over from before the loss never runs"

    def test_a_chunk_from_before_a_loss_does_not_run_once_an_episode_starts(
        self, lib: FakeRobotLib, robot: Robot, seen: list[tuple[int, int | None]]
    ) -> None:
        lib.boundary(_started(4))
        lib.deliver(0, 1, [[0.0]], episode_id=4)
        lib.connection(b"disconnected", 0, b"sess_1", None)
        lib.boundary(_started(1))
        lib.deliver(1, 2, [[0.0]], episode_id=1)
        assert robot.dispatch() == 1
        assert seen == [(1, 1)]

    def test_an_episode_numbered_lower_is_one_of_a_new_session(
        self, lib: FakeRobotLib, robot: Robot, seen: list[tuple[int, int | None]]
    ) -> None:
        # Its start heard before the loss was, on another thread.
        lib.boundary(_started(4))
        lib.boundary(_ended(4))
        lib.boundary(_started(1))
        lib.deliver(0, 1, [[0.0]], episode_id=1)
        assert robot.dispatch() == 1

    def test_a_start_heard_late_does_not_bring_back_an_episode_that_is_over(
        self, lib: FakeRobotLib, robot: Robot, seen: list[tuple[int, int | None]]
    ) -> None:
        robot.start_episode()
        lib.deliver(0, 1, [[0.0]], episode_id=1)
        robot.start_episode()
        # The library's thread is behind the two replies.
        lib.boundary(_started(1))
        assert robot.dispatch() == 0
        lib.boundary(_started(2))
        lib.deliver(1, 2, [[0.0]], episode_id=2)
        assert robot.dispatch() == 1
        assert seen == [(1, 2)]

    def test_a_robot_closed_and_connected_again_starts_afresh(
        self, lib: FakeRobotLib, robot: Robot, seen: list[tuple[int, int | None]]
    ) -> None:
        lib.boundary(_started(4))
        lib.boundary(_ended(4))
        robot.close()
        robot.connect().result(5)
        lib.deliver(0, 1, [[0.0]], episode_id=1)
        assert robot.dispatch() == 1

    async def test_with_a_loop_a_chunk_left_waiting_does_not_run_either(
        self, lib: FakeRobotLib, robot: Robot
    ) -> None:
        seen: list[int] = []
        first, go_on, done = asyncio.Event(), asyncio.Event(), asyncio.Event()

        async def on_actions(actions: Actions) -> None:
            seen.append(actions.step)
            first.set()
            await go_on.wait()
            if actions.episode_id == 2:
                done.set()

        robot.on_actions(on_actions)
        lib.boundary(_started(1))
        lib.deliver(0, 1, [[0.0]], episode_id=1)
        lib.deliver(1, 2, [[0.0]], episode_id=1)
        await asyncio.wait_for(first.wait(), 1.0)
        lib.boundary(_started(2))
        lib.deliver(2, 3, [[0.0]], episode_id=2)
        go_on.set()
        await asyncio.wait_for(done.wait(), 1.0)
        assert seen == [0, 2]


class TestRunEpisodes:
    def test_run_episodes_sets_the_scene_before_each_and_returns_a_result_per_episode(
        self, robot: Robot, lib: FakeRobotLib
    ) -> None:
        def before_each(index: int) -> None:
            # The scene is set while no episode runs.
            assert lib.running_episode is None
            lib.episode_calls.append(("before_each", index))

        results = robot.run_episodes("pick the cube", 3, before_each, max_steps=20).result(5)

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
        # One run of the library's loop, released.
        assert lib.episodes_runs == {}
        assert len(lib.freed_episodes_runs) == 1

    def test_run_episodes_hands_the_loop_its_task_count_and_max_steps(
        self, robot: Robot, lib: FakeRobotLib
    ) -> None:
        seen: list[tuple[Any, ...]] = []
        wait = lib.reactor_episodes_run_wait

        def record(run: Any, timeout_ms: Any, results_out: Any, error_out: Any) -> int:
            start, count, max_steps, before_each = lib.episodes_runs[run.value]
            seen.append((json.loads(start), count, max_steps, bool(before_each)))
            return wait(run, timeout_ms, results_out, error_out)

        lib.reactor_episodes_run_wait = record  # type: ignore[method-assign]
        robot.run_episodes(None, 2).result(5)
        robot.run_episodes("pick", 1, max_steps=5).result(5)
        assert seen == [({}, 2, -1, True), ({"task": "pick"}, 1, 5, True)]
        assert robot.run_episodes("pick", 0).result(5) == []
        assert len(seen) == 2, "no episode to run: the library is not called"

    def test_the_first_library_error_stops_the_runs_with_its_status(
        self, robot: Robot, lib: FakeRobotLib
    ) -> None:
        called: list[int] = []
        lib.episode_status = _ffi.ROBOT_NOT_CONNECTED
        lib.error_message = b"the robot is not connected"
        with pytest.raises(NotConnectedError, match="not connected"):
            robot.run_episodes(None, 3, called.append).result(5)
        assert called == [0]
        assert lib.episodes_runs == {}

    def test_an_episode_runs_until_it_ends_with_no_limit_of_the_robots_own(
        self, robot: Robot, lib: FakeRobotLib
    ) -> None:
        with robot.episode(task="pick the cube") as ep:
            result = ep.run().result(5)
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
        robot.start_episode().run(max_steps=1).result(5)

        assert sent.is_set(), "send() waited on the running episode"
        assert len(lib.sent) == 1

    def test_a_robot_that_lost_its_session_raises_and_releases_the_run(
        self, robot: Robot, lib: FakeRobotLib
    ) -> None:
        episode = robot.start_episode()
        lib.run_status = _ffi.ROBOT_NOT_CONNECTED
        lib.error_message = b"the robot disconnected while episode 1 ran"
        with pytest.raises(NotConnectedError, match="disconnected"):
            episode.run().result(5)
        assert lib.runs == {}

    def test_the_first_error_stops_the_runs(self, robot: Robot, lib: FakeRobotLib) -> None:
        def before_each(index: int) -> None:
            if index == 1:
                raise RuntimeError("the scene could not be reset")

        with pytest.raises(RuntimeError, match="reset") as raised:
            robot.run_episodes(None, 3, before_each).result(5)
        assert [call for call, _ in lib.episode_calls] == ["start", "run"]
        # The exception before_each raised, as it raised it.
        assert type(raised.value) is RuntimeError
        assert lib.episodes_runs == {}

    def test_an_error_in_episode_3_of_5_keeps_episodes_1_and_2_on_the_exception(
        self, robot: Robot, lib: FakeRobotLib
    ) -> None:
        lib.fail_in = 3
        with pytest.raises(RobotError, match="episode 3 failed") as raised:
            robot.run_episodes("pick", 5, max_steps=4).result(5)
        finished = raised.value.finished  # type: ignore[attr-defined]
        assert [s.episode.id for s in finished] == [1, 2]
        assert all(s.episode.task == "pick" for s in finished)
        # The library ended episode 3, in progress, as aborted.
        assert lib.episode_calls[-1] == ("end", (3, 1))
        assert lib.running_episode is None
        assert lib.episodes_runs == {}

    def test_the_run_runs_on_a_thread_of_its_own_and_returns_a_future(
        self, robot: Robot, lib: FakeRobotLib
    ) -> None:
        threads: list[str] = []
        future = robot.run_episodes(
            None, 2, lambda i: threads.append(threading.current_thread().name)
        )
        assert isinstance(future, reactor_robot.RobotFuture)
        assert [s.episode.id for s in future.result(5)] == [1, 2]
        assert threads and threading.current_thread().name not in threads
        assert lib.episodes_waits == [-1], "one wait, to the end of the run"

    def test_cancelling_the_future_aborts_the_episode_in_progress(
        self, robot: Robot, lib: FakeRobotLib
    ) -> None:
        lib.block_in = 2
        future = robot.run_episodes(None, 3, max_steps=4)
        assert lib.blocked.wait(5)
        assert future.cancel()
        with pytest.raises(concurrent.futures.CancelledError):
            future.result(5)
        assert lib.cancelled_episodes_runs
        assert future._settled.wait(5)  # type: ignore[attr-defined]
        assert lib.episode_calls[-1] == ("end", (2, 1))
        assert lib.episodes_runs == {}

    def test_ctrl_c_cancels_the_run_aborts_the_episode_and_is_raised_again(
        self, robot: Robot, lib: FakeRobotLib
    ) -> None:
        lib.block_in = 2
        future = robot.run_episodes(None, 3, max_steps=4)

        class CtrlC:
            """The wait of `result`, which Ctrl-C interrupts once episode 2 runs:
            Python raises KeyboardInterrupt out of the wait then."""

            def __init__(self, inner: Any) -> None:
                self._inner = inner

            def result(self, timeout: float | None = None) -> Any:
                assert lib.blocked.wait(5)
                raise KeyboardInterrupt

            def __getattr__(self, name: str) -> Any:
                return getattr(self._inner, name)

        future._future = CtrlC(future._future)  # type: ignore[assignment]
        with pytest.raises(KeyboardInterrupt) as raised:
            future.result(10)
        assert lib.cancelled_episodes_runs, "the run was cancelled"
        # The episode in progress was aborted before Ctrl-C was raised again;
        # the one that finished before is kept.
        assert lib.episode_calls[-1] == ("end", (2, 1))
        assert [s.episode.id for s in raised.value.finished] == [1]  # type: ignore[attr-defined]
        assert lib.episodes_runs == {}

    def test_an_exception_of_before_each_has_the_finished_episodes(
        self, robot: Robot, lib: FakeRobotLib
    ) -> None:
        def before_each(index: int) -> None:
            if index == 2:
                raise RuntimeError("the scene could not be reset")

        with pytest.raises(RuntimeError) as raised:
            robot.run_episodes(None, 3, before_each).result(5)
        assert [s.episode.id for s in raised.value.finished] == [1, 2]  # type: ignore[attr-defined]

    def test_a_keyboard_interrupt_in_before_each_stops_the_runs_too(
        self, robot: Robot, lib: FakeRobotLib
    ) -> None:
        def before_each(index: int) -> None:
            raise KeyboardInterrupt

        with pytest.raises(KeyboardInterrupt):
            robot.run_episodes(None, 3, before_each).result(5)
        assert lib.episode_calls == []

    def test_arguments_out_of_range_are_refused(self, robot: Robot, lib: FakeRobotLib) -> None:
        with pytest.raises(InvalidArgumentError, match="max_steps"):
            robot.start_episode().run(max_steps=-1)
        with pytest.raises(ValueError, match="count"):
            robot.run_episodes(None, -1)
        with pytest.raises(InvalidArgumentError, match="max_steps"):
            robot.run_episodes(None, 1, max_steps=-1)
        with pytest.raises(RuntimeError, match="not started by a Robot"):
            reactor_robot.Episode(id=1, task=None, seed=None, metadata={}).run()


class TestEpisodeResults:
    def test_an_episodes_steps_are_read_with_every_field(
        self, robot: Robot, lib: FakeRobotLib
    ) -> None:
        episode = robot.start_episode(task="pick the cube")
        (step,) = episode.steps().result(5)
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
        recording = episode.record(tmp_path / "ep").result(5)
        assert lib.recorded == [(episode.id, str(tmp_path / "ep"))]
        assert recording.path == tmp_path / "ep"
        assert recording.session_id == "sess_1"
        assert recording.episode["result"] == "success"
        assert (recording.cameras, recording.steps) == (["scene"], [4, 5])
        # By its id as well as by the episode.
        robot.record_episode(7, "elsewhere").result(5)
        assert lib.recorded[-1] == (7, "elsewhere")

    def test_a_failed_read_raises_with_the_library_message(
        self, robot: Robot, lib: FakeRobotLib
    ) -> None:
        lib.results_status = _ffi.ROBOT_CORE_ERROR
        lib.error_message = b"session sess_1 has no step results"
        with pytest.raises(RobotError, match="no step results"):
            robot.episode_steps(1).result(5)
        lib.results_status = _ffi.ROBOT_INVALID_ARGUMENT
        lib.error_message = b"ep is not empty"
        with pytest.raises(InvalidArgumentError, match="not empty"):
            robot.record_episode(1, "ep").result(5)

    def test_an_episode_not_started_by_a_robot_has_no_results(self) -> None:
        episode = reactor_robot.Episode(id=1, task=None, seed=None, metadata={})
        with pytest.raises(RuntimeError, match="not started by a Robot"):
            episode.steps()
        with pytest.raises(RuntimeError, match="not started by a Robot"):
            episode.record("ep")


# ── against the real library ─────────────────────────────────────────────


def _library_available() -> bool:
    try:
        return Path(_ffi._find_robot_lib()).is_file()
    except FileNotFoundError:
        return False


needs_library = pytest.mark.skipif(
    not _library_available(),
    reason="libreactor_robot not built; run `cargo build -p reactor-robot-lib --release`",
)


@needs_library
class TestExecuted:
    def test_a_report_names_the_rows_played_and_returns_the_chunks_step(
        self, lib: FakeRobotLib, robot: Robot
    ) -> None:
        lib.executed_step = 12

        assert robot.executed(32) == 12
        assert robot.executed(0) == 12
        assert lib.executed_rows == [32, 0]

    @pytest.mark.parametrize("rows", [1.0, "3", None, True])
    def test_rows_must_be_an_int(self, lib: FakeRobotLib, robot: Robot, rows: Any) -> None:
        with pytest.raises(TypeError, match="rows must be an int"):
            robot.executed(rows)
        assert lib.executed_rows == []

    @pytest.mark.parametrize("rows", [-1, 2**64, 2**64 + 3])
    def test_rows_out_of_a_uint64_are_refused_before_the_library(
        self, lib: FakeRobotLib, robot: Robot, rows: int
    ) -> None:
        # ctypes would wrap 2**64 + 3 to 3, a made-up count.
        with pytest.raises(InvalidArgumentError, match="from 0 to"):
            robot.executed(rows)
        assert lib.executed_rows == []

    def test_the_largest_uint64_reaches_the_library_unchanged(
        self, lib: FakeRobotLib, robot: Robot
    ) -> None:
        robot.executed(2**64 - 1)
        assert lib.executed_rows == [2**64 - 1]

    def test_a_robot_whose_chunks_execute_plays_is_refused(
        self, lib: FakeRobotLib, robot: Robot
    ) -> None:
        # The library refuses it; the binding raises what it said.
        lib.executed_status = _ffi.ROBOT_INVALID_ARGUMENT
        lib.error_message = b"execute() plays this robot's chunks and reports them already"

        with pytest.raises(InvalidArgumentError, match="reports them already"):
            robot.executed(1)

    def test_a_robot_that_is_not_connected_is_told_so(
        self, lib: FakeRobotLib, robot: Robot
    ) -> None:
        lib.executed_status = _ffi.ROBOT_NOT_CONNECTED
        lib.error_message = b"not connected"

        with pytest.raises(NotConnectedError):
            robot.executed(1)

    def test_a_library_without_the_report_says_it_is_too_old(
        self, lib: FakeRobotLib, robot: Robot, monkeypatch: pytest.MonkeyPatch
    ) -> None:
        monkeypatch.setattr(_ffi, "has_robot_executed", lambda _lib: False)

        with pytest.raises(RobotError, match="newer libreactor_robot"):
            robot.executed(1)


class TestRealLibrary:
    def test_the_library_exports_every_robot_function(self) -> None:
        assert _ffi.has_robot(_ffi.get_robot_lib())
        assert _ffi.has_robot_executed(_ffi.get_robot_lib())

    def test_the_episode_loop_refuses_null_handles(self) -> None:
        lib = _ffi.get_robot_lib()
        assert _ffi.has_robot_episodes_runs(lib)

        run, error = ctypes.c_void_p(), ctypes.c_void_p()
        status = lib.reactor_robot_episodes_run(
            None, None, 1, -1, None, None, ctypes.byref(run), ctypes.byref(error)
        )
        with pytest.raises(InvalidArgumentError, match="null"):
            reactor_robot._robot._check(lib, status, error)
        assert run.value is None
        results = ctypes.c_void_p()
        status = lib.reactor_episodes_run_wait(None, -1, ctypes.byref(results), ctypes.byref(error))
        with pytest.raises(InvalidArgumentError, match="null"):
            reactor_robot._robot._check(lib, status, error)
        lib.reactor_episodes_run_cancel(None)
        lib.reactor_episodes_run_free(None)

    def test_the_clock_never_goes_back(self) -> None:
        readings = [reactor_robot.now_us() for _ in range(1000)]

        assert readings == sorted(readings)
        assert readings[0] >= 0

    def test_a_config_the_library_refuses_is_an_invalid_argument(self) -> None:
        lib = _ffi.get_robot_lib()
        handle, error = ctypes.c_void_p(), ctypes.c_void_p()

        status = lib.reactor_robot_connect(
            b'{"model": "m"}', ctypes.byref(handle), ctypes.byref(error)
        )
        with pytest.raises(InvalidArgumentError, match="api_url"):
            reactor_robot._robot._check(lib, status, error)
        assert handle.value is None

    def test_null_handles_are_answered_not_crashed_on(self) -> None:
        lib = _ffi.get_robot_lib()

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
        assert lib.reactor_robot_halt(None, None, 0, None) == _ffi.ROBOT_INVALID_ARGUMENT
        assert lib.reactor_robot_resume(None) == _ffi.ROBOT_INVALID_ARGUMENT
        assert lib.reactor_robot_halted(None, None) == _ffi.ROBOT_INVALID_ARGUMENT
        assert lib.reactor_robot_on_hold(None, None, None) == _ffi.ROBOT_INVALID_ARGUMENT
        assert lib.reactor_robot_on_episode(None, None, None) == _ffi.ROBOT_INVALID_ARGUMENT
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
