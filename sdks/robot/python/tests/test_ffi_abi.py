"""The ABI version check that runs before libreactor_robot's signatures are used."""

from __future__ import annotations

import ctypes
from typing import Any

import pytest

from reactor_robot import _ffi


class _Version:
    """Stands for `reactor_robot_abi_version` in a loaded library."""

    def __init__(self, version: int) -> None:
        self.version = version
        self.restype: Any = None
        self.argtypes: Any = None

    def __call__(self) -> int:
        return self.version


class _Lib:
    pass


def _lib(version: int | None) -> Any:
    lib = _Lib()
    if version is not None:
        lib.reactor_robot_abi_version = _Version(version)  # type: ignore[attr-defined]
    return lib


def test_the_version_is_seven() -> None:
    assert _ffi.ABI_VERSION == 7


def test_a_library_of_the_same_version_passes() -> None:
    lib = _lib(_ffi.ABI_VERSION)
    _ffi._check_abi_version(lib)
    assert lib.reactor_robot_abi_version.restype is ctypes.c_uint32


def test_a_library_of_another_version_is_refused_naming_both() -> None:
    with pytest.raises(_ffi.AbiMismatchError) as caught:
        _ffi._check_abi_version(_lib(_ffi.ABI_VERSION - 1))
    message = str(caught.value)
    assert str(_ffi.ABI_VERSION) in message
    assert str(_ffi.ABI_VERSION - 1) in message


def test_a_library_without_the_version_function_is_refused() -> None:
    with pytest.raises(_ffi.AbiMismatchError, match="predates"):
        _ffi._check_abi_version(_lib(None))
