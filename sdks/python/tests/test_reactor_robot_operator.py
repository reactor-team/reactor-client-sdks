"""`reactor_robot.Operator` against a faked `libreactor_ffi`.

The fake implements the operator's C ABI over plain Python data, resolving
names to watch as the library does: a camera's name to its view, any other
name to that output.

The tests at the end run against the real library and skip without a build.
"""

from __future__ import annotations

import ctypes
import json
from pathlib import Path
from typing import Any

import pytest

import reactor_robot
from reactor_robot import (
    InvalidArgumentError,
    NotConnectedError,
    Operator,
    RobotError,
    UnknownTrackError,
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
        return 0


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
        error = ctypes.c_void_p()
        status = lib.reactor_operator_watch(None, b"[]", None, ctypes.byref(error))
        with pytest.raises(InvalidArgumentError, match="null"):
            reactor_robot._robot._check(lib, status, error)
