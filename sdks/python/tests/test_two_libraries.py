"""libreactor_ffi and libreactor_robot, loaded and used in one process.

`reactor_sdk` and `reactor_sdk.robot` each call their own native library, and
an application may use both: a `Reactor` session and a robot side by side.
Each library carries its own async runtime and its own libwebrtc, so this
checks that both load together and that each answers its own calls. A string
goes back to the library that made it: `reactor_free_string` for
libreactor_ffi, `reactor_robot_free_string` for libreactor_robot.

Skipped unless both libraries are built (`cargo build -p reactor-ffi -p
reactor-robot-lib --release`).
"""

from __future__ import annotations

import ctypes
from pathlib import Path

import pytest

from reactor_sdk import _ffi


def _available(find) -> bool:
    try:
        return Path(find()).is_file()
    except FileNotFoundError:
        return False


pytestmark = pytest.mark.skipif(
    not (_available(_ffi._find_lib) and _available(_ffi._find_robot_lib)),
    reason=(
        "libreactor_ffi or libreactor_robot not built; run "
        "`cargo build -p reactor-ffi -p reactor-robot-lib --release`"
    ),
)


def test_the_two_libraries_load_side_by_side() -> None:
    lib = _ffi.get_lib()
    robot_lib = _ffi.get_robot_lib()

    assert lib is not robot_lib
    assert Path(lib._name).resolve() != Path(robot_lib._name).resolve()
    # Each library exports only its own half of the ABI.
    assert not hasattr(lib, "reactor_robot_connect")
    assert not hasattr(robot_lib, "reactor_create")


def test_each_library_answers_its_own_calls() -> None:
    lib = _ffi.get_lib()
    robot_lib = _ffi.get_robot_lib()

    assert lib.reactor_abi_version() == _ffi.ABI_VERSION
    assert lib.reactor_status(None) == b"disconnected"

    first = robot_lib.reactor_robot_clock_now_us()
    assert first >= 0
    assert robot_lib.reactor_robot_clock_now_us() >= first


def test_each_library_releases_its_own_strings() -> None:
    lib = _ffi.get_lib()
    robot_lib = _ffi.get_robot_lib()

    # A robot connect refused at once hands back a message from libreactor_robot.
    connect, error = ctypes.c_void_p(), ctypes.c_void_p()
    status = robot_lib.reactor_robot_connect(
        b"not json", ctypes.byref(connect), ctypes.byref(error)
    )
    assert status == _ffi.ROBOT_INVALID_ARGUMENT
    assert connect.value is None
    assert error.value
    assert ctypes.string_at(error.value)
    robot_lib.reactor_robot_free_string(error)
    robot_lib.reactor_robot_free_string(None)

    # And libreactor_ffi still releases its own, in the same process.
    names = lib.reactor_tracks(None)
    if names:
        lib.reactor_free_string(names)
    lib.reactor_free_string(None)
