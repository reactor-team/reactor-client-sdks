"""`Robot.connect` and the robot as a context manager, against the faked
`libreactor_robot` in `conftest.py`."""

from __future__ import annotations

import asyncio
import concurrent.futures
import ctypes
import threading
from typing import Any

import pytest

import reactor_robot
from reactor_robot import (
    InvalidArgumentError,
    Robot,
    RobotError,
    RobotFuture,
    UnknownCameraError,
    _ffi,
)
from reactor_robot._auth import LOCAL_API_URL

from .conftest import FakeRobotLib, _eventually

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
        monkeypatch.setattr(_ffi, "get_robot_lib", lambda: object())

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
        with pytest.raises(RobotError, match="newer libreactor_robot"):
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
        with pytest.raises(RobotError, match="newer libreactor_robot"):
            robot.run_episode(episode)
        assert robot.end_episode(episode).result(5) is True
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
