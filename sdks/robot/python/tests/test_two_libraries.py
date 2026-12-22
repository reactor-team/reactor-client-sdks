"""libreactor_ffi and libreactor_robot, loaded and used in one process.

An application may use `reactor_sdk` and `reactor_robot` side by side: a
`Reactor` session and a robot. Each package calls its own native library, and
each library carries its own async runtime and its own libwebrtc, so this
checks that both load together and that each answers its own calls. A string
goes back to the library that made it: `reactor_free_string` for
libreactor_ffi, `reactor_robot_free_string` for libreactor_robot.

This package does not depend on reactor-sdk, so libreactor_ffi is loaded here
with plain ctypes, found as reactor_sdk finds it in a checkout:
``REACTOR_FFI_LIB``, else the workspace's ``target/release``.

Skipped unless both libraries are built (`cargo build -p reactor-ffi -p
reactor-robot-lib --release`).
"""

from __future__ import annotations

import ctypes
import os
import sys
from pathlib import Path

import pytest

from reactor_robot import _ffi

_REPO_ROOT = Path(__file__).resolve().parents[4]


def _ffi_lib_path() -> Path | None:
    if path := os.environ.get("REACTOR_FFI_LIB"):
        return Path(path)
    name = {"darwin": "libreactor_ffi.dylib", "win32": "reactor_ffi.dll"}.get(
        sys.platform, "libreactor_ffi.so"
    )
    candidate = _REPO_ROOT / "target" / "release" / name
    return candidate if candidate.is_file() else None


def _robot_lib_available() -> bool:
    try:
        return Path(_ffi._find_robot_lib()).is_file()
    except FileNotFoundError:
        return False


_FFI_LIB = _ffi_lib_path()

pytestmark = pytest.mark.skipif(
    _FFI_LIB is None or not _FFI_LIB.is_file() or not _robot_lib_available(),
    reason=(
        "libreactor_ffi or libreactor_robot not built; run "
        "`cargo build -p reactor-ffi -p reactor-robot-lib --release`"
    ),
)


@pytest.fixture(scope="module")
def ffi_lib() -> ctypes.CDLL:
    """libreactor_ffi, with the few signatures these tests call."""
    assert _FFI_LIB is not None
    lib = ctypes.CDLL(str(_FFI_LIB))
    lib.reactor_abi_version.restype = ctypes.c_uint32
    lib.reactor_abi_version.argtypes = []
    lib.reactor_status.restype = ctypes.c_char_p
    lib.reactor_status.argtypes = [ctypes.c_void_p]
    lib.reactor_tracks.restype = ctypes.c_void_p
    lib.reactor_tracks.argtypes = [ctypes.c_void_p]
    lib.reactor_free_string.restype = None
    lib.reactor_free_string.argtypes = [ctypes.c_void_p]
    return lib


def test_the_two_libraries_load_side_by_side(ffi_lib: ctypes.CDLL) -> None:
    robot_lib = _ffi.get_robot_lib()

    assert ffi_lib is not robot_lib
    assert Path(ffi_lib._name).resolve() != Path(robot_lib._name).resolve()
    # Each library exports only its own half of the ABI.
    assert not hasattr(ffi_lib, "reactor_robot_connect")
    assert not hasattr(robot_lib, "reactor_create")


def test_each_library_answers_its_own_calls(ffi_lib: ctypes.CDLL) -> None:
    robot_lib = _ffi.get_robot_lib()

    assert ffi_lib.reactor_abi_version() > 0
    assert ffi_lib.reactor_status(None) == b"disconnected"

    first = robot_lib.reactor_robot_clock_now_us()
    assert first >= 0
    assert robot_lib.reactor_robot_clock_now_us() >= first


def test_each_library_releases_its_own_strings(ffi_lib: ctypes.CDLL) -> None:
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
    names = ffi_lib.reactor_tracks(None)
    if names:
        ffi_lib.reactor_free_string(names)
    ffi_lib.reactor_free_string(None)
