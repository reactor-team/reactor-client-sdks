"""`reactor_robot.Operator` against a faked `libreactor_ffi`.

The fake implements the operator's C ABI over plain Python data, resolving
names to watch as the library does: a camera's name to its view, any other
name to that output. It hands joined actions to the operator's callback as the
library's thread does, building the native struct the library would.

The tests at the end run against the real library and skip without a build.
"""

from __future__ import annotations

import asyncio
import ctypes
import json
import threading
from pathlib import Path
from typing import Any

import pytest

import reactor_robot
from reactor_robot import (
    InvalidArgumentError,
    NotConnectedError,
    Operator,
    OperatorActions,
    RobotError,
    UnknownTrackError,
    ViewFrame,
)
from reactor_sdk import _ffi


def _value(arg: Any) -> Any:
    """What a ctypes scalar argument holds, as the library would read it."""
    return arg.value if hasattr(arg, "value") else arg


class FakeOperatorLib:
    """The operator half of the C ABI, plus `reactor_free_string`."""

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
        self.destroy_status = 0

    def deliver(self, step: int, frames: dict[str, bytes], missing: list[str]) -> None:
        """Hand the operator's callback the actions of `step`, joined to
        `frames` (camera to pixels) and naming `missing`, as the library's
        thread does: on another thread, with every pointer borrowed."""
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
            ),
            frames=native_frames if frames else None,
            frame_count=len(frames),
            missing=native_missing if missing else None,
            missing_count=len(missing),
        )
        thread = threading.Thread(target=self.on_actions, args=(ctypes.pointer(raw), None))
        thread.start()
        thread.join()
        del keep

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

    def reactor_free_string(self, ptr: Any) -> None:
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
        return self.destroy_status


@pytest.fixture
def lib(monkeypatch: pytest.MonkeyPatch) -> FakeOperatorLib:
    fake = FakeOperatorLib()
    monkeypatch.setattr(_ffi, "get_lib", lambda: fake)
    return fake


@pytest.fixture
def operator(lib: FakeOperatorLib) -> Operator:
    return Operator.connect("sess_1", local=True, api_url="http://localhost:8080")


class TestConnect:
    def test_sends_the_configuration_as_the_library_reads_it(self, lib: FakeOperatorLib) -> None:
        Operator.connect("sess_1", "tok", api_url="http://x")

        assert lib.connect_config == {
            "api_url": "http://x",
            "session_id": "sess_1",
            "jwt": "tok",
            "local": False,
        }

    def test_a_frame_window_is_sent_when_given(self, lib: FakeOperatorLib) -> None:
        Operator.connect("sess_1", local=True, frame_window_ms=500)

        assert lib.connect_config is not None
        assert lib.connect_config["frame_window_ms"] == 500

    def test_a_failed_connect_raises_with_the_library_message_and_frees_it(
        self, lib: FakeOperatorLib
    ) -> None:
        lib.connect_status = _ffi.ROBOT_CORE_ERROR
        lib.error_message = b"session sess_9 not found"

        with pytest.raises(RobotError, match="sess_9") as error:
            Operator.connect("sess_9", local=True)

        assert error.value.status == _ffi.ROBOT_CORE_ERROR
        assert lib.freed_strings == [ctypes.addressof(lib._strings[-1])]

    def test_a_library_without_the_operator_functions_is_refused(
        self, monkeypatch: pytest.MonkeyPatch
    ) -> None:
        monkeypatch.setattr(_ffi, "get_lib", lambda: object())

        with pytest.raises(RuntimeError, match="no operator functions"):
            Operator.connect("sess_1", local=True)


class TestWatch:
    def test_nothing_is_watched_after_connect(self, operator: Operator) -> None:
        assert operator.watched == ()

    def test_a_camera_name_watches_its_view(self, lib: FakeOperatorLib, operator: Operator) -> None:
        assert operator.watch(["scene"]) == ("scene_view",)
        assert operator.watched == ("scene_view",)
        assert lib.resumed == ["scene_view"]
        # The library's JSON was released.
        assert lib.freed_strings == [ctypes.addressof(lib._strings[-1])]

    def test_a_new_watch_replaces_the_last(self, lib: FakeOperatorLib, operator: Operator) -> None:
        operator.watch(["scene", "main_video"])

        assert operator.watch(iter(["wrist"])) == ("wrist_view",)
        assert operator.watch([]) == ()
        assert lib.resumed == []

    def test_an_unknown_name_raises_and_keeps_what_was_watched(
        self, lib: FakeOperatorLib, operator: Operator
    ) -> None:
        operator.watch(["scene"])

        with pytest.raises(UnknownTrackError, match="elbow") as error:
            operator.watch(["wrist", "elbow"])

        assert error.value.status == _ffi.ROBOT_UNKNOWN_TRACK
        assert isinstance(error.value, LookupError)
        assert operator.watched == ("scene_view",)

    def test_a_session_no_longer_ready_raises(
        self, lib: FakeOperatorLib, operator: Operator
    ) -> None:
        lib.watch_status = _ffi.ROBOT_NOT_CONNECTED
        lib.error_message = b"the operator is not connected"

        with pytest.raises(NotConnectedError):
            operator.watch(["scene"])

    def test_a_name_that_is_not_a_string_is_refused_before_the_library(
        self, lib: FakeOperatorLib, operator: Operator
    ) -> None:
        with pytest.raises(TypeError):
            operator.watch(["scene", 3])  # type: ignore[list-item]

        assert lib.resumed == []

    def test_close_destroys_the_operator_once(
        self, lib: FakeOperatorLib, operator: Operator
    ) -> None:
        operator.watch(["scene"])

        operator.close()
        operator.close()

        assert lib.destroyed == [7]
        assert operator.watched == ()
        with pytest.raises(RuntimeError, match="closed"):
            operator.watch(["scene"])


class TestActions:
    def test_the_callback_gets_the_actions_joined_to_their_frames_and_the_missing(
        self, lib: FakeOperatorLib, operator: Operator
    ) -> None:
        got: list[OperatorActions] = []
        operator.on_actions(got.append)

        lib.deliver(3, {"wrist": b"\x02" * 8, "scene": b"\x01" * 8}, ["elbow"])
        assert got == []  # not on the library's thread
        assert operator.dispatch() == 1

        (a,) = got
        assert (a.step, a.capture_time_us) == (3, 1_099_000)
        assert a.chunk == ((3.0, 0.5),)
        assert a.names == ("j0", "j1")
        assert a.frames == {
            "scene": ViewFrame(width=1, height=2, data=b"\x01" * 8, capture_time_us=1_099_000),
            "wrist": ViewFrame(width=1, height=2, data=b"\x02" * 8, capture_time_us=1_099_000),
        }
        assert a.missing == ("elbow",)
        assert isinstance(a, reactor_robot.Actions)

    def test_nothing_found_and_nothing_missing_are_empty(
        self, lib: FakeOperatorLib, operator: Operator
    ) -> None:
        got: list[OperatorActions] = []
        operator.on_actions(got.append)

        lib.deliver(0, {}, [])
        operator.dispatch()

        assert got[0].frames == {}
        assert got[0].missing == ()

    def test_the_iterator_yields_every_actions_in_the_order_they_arrived(
        self, lib: FakeOperatorLib, operator: Operator
    ) -> None:
        async def run() -> tuple[list[int], list[int]]:
            first = operator.actions()
            second = operator.actions()
            for step in range(5):
                await asyncio.to_thread(lib.deliver, step, {"scene": b"\x00" * 4}, [])
            await asyncio.sleep(0)
            got_first = [(await first.__anext__()).step for _ in range(5)]
            got_second = [(await second.__anext__()).step for _ in range(5)]
            return got_first, got_second

        assert asyncio.run(run()) == ([0, 1, 2, 3, 4], [0, 1, 2, 3, 4])

    def test_a_full_iterator_drops_its_oldest_and_close_ends_it(
        self, lib: FakeOperatorLib, operator: Operator
    ) -> None:
        async def run() -> list[int]:
            stream = operator.actions(maxsize=2)
            for step in range(4):
                await asyncio.to_thread(lib.deliver, step, {}, [])
            await asyncio.sleep(0)
            operator.close()
            return [a.step async for a in stream]

        assert asyncio.run(run()) == [2, 3]

    def test_aclose_stops_one_iterator_and_not_the_callback(
        self, lib: FakeOperatorLib, operator: Operator
    ) -> None:
        async def run() -> tuple[list[int], list[int]]:
            seen: list[int] = []

            async def callback(a: OperatorActions) -> None:
                await asyncio.sleep(0)
                seen.append(a.step)

            operator.on_actions(callback)
            stream = operator.actions()
            await stream.aclose()
            await asyncio.to_thread(lib.deliver, 0, {}, [])
            await asyncio.to_thread(lib.deliver, 1, {}, [])
            for _ in range(10):
                await asyncio.sleep(0)
            return seen, [a.step async for a in stream]

        assert asyncio.run(run()) == ([0, 1], [])

    def test_actions_needs_a_running_loop_and_a_closed_operator_ends_at_once(
        self, operator: Operator
    ) -> None:
        with pytest.raises(RuntimeError):
            operator.actions()

        async def run() -> list[OperatorActions]:
            operator.close()
            return [a async for a in operator.actions()]

        assert asyncio.run(run()) == []

    def test_two_threads_dispatching_never_overlap_and_keep_the_order(
        self, lib: FakeOperatorLib, operator: Operator
    ) -> None:
        inside = threading.Event()
        release = threading.Event()
        seen: list[int] = []
        overlap: list[int] = []
        running = threading.Lock()

        def on_actions(actions: OperatorActions) -> None:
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

        operator.on_actions(on_actions)
        lib.deliver(0, {}, [])
        lib.deliver(1, {}, [])
        first = threading.Thread(target=operator.dispatch)
        first.start()
        assert inside.wait(5)
        second = threading.Thread(target=operator.dispatch, kwargs={"timeout": 1.0})
        second.start()
        release.set()
        first.join(5)
        second.join(5)

        assert overlap == []
        assert seen == [0, 1]

    def test_actions_queued_for_dispatch_never_run_after_close(
        self, lib: FakeOperatorLib, operator: Operator
    ) -> None:
        seen: list[int] = []
        operator.on_actions(lambda a: seen.append(a.step))
        lib.deliver(0, {}, [])

        operator.close()

        assert operator.dispatch() == 0
        assert seen == []

    async def test_actions_queued_on_a_loop_never_run_after_close(
        self, lib: FakeOperatorLib, operator: Operator
    ) -> None:
        seen: list[int] = []
        operator.on_actions(lambda a: seen.append(a.step))
        lib.deliver(0, {}, [])  # queued on this loop, not run yet

        operator.close()
        await asyncio.sleep(0.05)

        assert seen == []

    def test_a_close_with_a_delivery_still_running_keeps_the_callback_alive(
        self, lib: FakeOperatorLib, operator: Operator
    ) -> None:
        lib.destroy_status = -1

        operator.close()

        assert operator._trampoline in reactor_robot._robot._WEDGED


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
    def test_the_library_exports_every_operator_function(self) -> None:
        assert _ffi.has_operator(_ffi.get_lib())

    def test_a_config_without_a_session_is_an_invalid_argument(self) -> None:
        lib = _ffi.get_lib()
        handle, error = ctypes.c_void_p(), ctypes.c_void_p()

        status = lib.reactor_operator_connect(
            b'{"api_url": "http://x"}', ctypes.byref(handle), ctypes.byref(error)
        )
        with pytest.raises(InvalidArgumentError, match="session_id"):
            reactor_robot._robot._check(lib, status, error)
        assert handle.value is None

    def test_null_handles_are_answered_not_crashed_on(self) -> None:
        lib = _ffi.get_lib()

        assert lib.reactor_operator_destroy(None) == 0
        assert lib.reactor_operator_on_actions(None, None, None) == _ffi.ROBOT_INVALID_ARGUMENT
        error = ctypes.c_void_p()
        status = lib.reactor_operator_watch(None, b"[]", None, ctypes.byref(error))
        with pytest.raises(InvalidArgumentError, match="null"):
            reactor_robot._robot._check(lib, status, error)
