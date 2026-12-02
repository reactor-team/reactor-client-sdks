"""The operator: joins a robot's running session and watches what the model
shows.

A thin layer over the operator's C ABI in libreactor_ffi, reached through the
same ctypes bindings as `reactor_sdk`. The library is loaded on first use, not
on import.
"""

from __future__ import annotations

import ctypes
import json
import threading
from collections.abc import Iterable
from typing import Any

from reactor_sdk import _ffi
from reactor_sdk._auth import DEFAULT_API_URL

from ._robot import RobotError, _check


def _lib() -> Any:
    lib = _ffi.get_lib()
    if not _ffi.has_operator(lib):
        raise RuntimeError(
            "the loaded libreactor_ffi has no operator functions; rebuild it with "
            "`cargo build -p reactor-ffi --release`"
        )
    return lib


class Operator:
    """An operator joined to the session a robot started.

    A model shows each camera it reads on an output of its own, the camera's
    view, named ``<camera>_view``. The runtime starts every output paused, and
    the operator resumes only what it watches::

        op = Operator.connect(robot_session_id, token)
        op.watch(["scene"])  # resumes scene_view, nothing else
        ...
        op.close()

    Build one with `Operator.connect`; release it with `close()`, which leaves
    the session without ending it.
    """

    def __init__(self, lib: Any, handle: int) -> None:
        """Wrap an operator `lib` connected. Use `Operator.connect`."""
        # The library the operator came from, kept so that releasing it never
        # depends on which library is loaded by then.
        self._lib = lib
        self._handle: int | None = handle
        self._lock = threading.Lock()
        self._watched: tuple[str, ...] = ()

    @classmethod
    def connect(
        cls,
        session_id: str,
        token: str | None = None,
        *,
        api_url: str = DEFAULT_API_URL,
        local: bool = False,
    ) -> Operator:
        """Join the running session `session_id`. Blocks until the session is
        ready; from async code, run it with `asyncio.to_thread`.

        Nothing is watched yet: no media arrives before `watch`.

        Args:
            session_id: The session to join, the one the robot started.
            token: A JWT that authorizes joining the session. Not needed with
                `local`.
            api_url: The API's base URL. Defaults to production.
            local: Talk to a local runtime's HTTP API, with no auth.

        Raises:
            InvalidArgumentError: The configuration was refused.
            RobotError: The session is not found or not running, or the
                transport failed.
        """
        config = {"api_url": api_url, "session_id": session_id, "jwt": token, "local": local}
        lib = _lib()
        handle = ctypes.c_void_p()
        error = ctypes.c_void_p()
        status = lib.reactor_operator_connect(
            json.dumps(config).encode(), ctypes.byref(handle), ctypes.byref(error)
        )
        _check(lib, status, error)
        if not handle.value:
            raise RobotError(_ffi.ROBOT_CORE_ERROR, "connect returned no operator")
        return cls(lib, handle.value)

    @property
    def watched(self) -> tuple[str, ...]:
        """The outputs the last successful `watch` resumed, in the model's
        order; empty before."""
        return self._watched

    def watch(self, names: Iterable[str]) -> tuple[str, ...]:
        """Watch exactly the tracks `names`, pausing every other output.

        A camera's name watches its view, ``<camera>_view``; any other name
        must be one of the model's outputs, and watches it. An empty `names`
        pauses everything. Blocks until every pause and resume is sent.

        Returns:
            The outputs now resumed, in the model's order.

        Raises:
            UnknownTrackError: A name is neither a camera with a view nor an
                output; nothing changed.
            NotConnectedError: The session is no longer ready; nothing changed.
            RobotError: A pause or resume failed; those before it took effect.
            RuntimeError: The operator is closed.
            TypeError: A name is not a string.
        """
        names = list(names)
        if not all(isinstance(name, str) for name in names):
            raise TypeError("watch(): every name must be a str")
        lib = self._lib
        watched = ctypes.c_void_p()
        error = ctypes.c_void_p()
        with self._lock:
            if self._handle is None:
                raise RuntimeError("watch(): the operator is closed")
            status = lib.reactor_operator_watch(
                ctypes.c_void_p(self._handle),
                json.dumps(names).encode(),
                ctypes.byref(watched),
                ctypes.byref(error),
            )
            _check(lib, status, error)
            result: tuple[str, ...] = ()
            if watched.value:
                result = tuple(json.loads(ctypes.string_at(watched.value)))
                lib.reactor_free_string(watched)
            self._watched = result
        return result

    def close(self) -> None:
        """Leave the session and release the operator; the session goes on.
        Idempotent."""
        with self._lock:
            handle, self._handle = self._handle, None
            self._watched = ()
        if handle is not None:
            self._lib.reactor_operator_destroy(ctypes.c_void_p(handle))

    def __del__(self) -> None:
        try:
            self.close()
        except Exception:
            pass
