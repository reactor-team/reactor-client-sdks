"""The robot SDK's errors, and the calls every module makes into the native
library to raise them."""

from __future__ import annotations

import ctypes
from typing import Any

from . import _ffi


class RobotError(Exception):
    """A call into the robot's native library failed.

    Attributes:
        status: The `REACTOR_ROBOT_*` status the library returned.
    """

    def __init__(self, status: int, message: str) -> None:
        super().__init__(message)
        self.status = status


class InvalidArgumentError(RobotError, ValueError):
    """An argument was refused: a configuration, a frame or a state."""


class NotConnectedError(RobotError):
    """The robot's session is no longer ready, so nothing was sent."""


class UnknownCameraError(RobotError):
    """A camera the model does not declare, or that the robot did not publish."""


class UnknownTrackError(RobotError, LookupError):
    """A name to watch is neither a camera of the model with a view nor one of
    its outputs."""


class CommandNotAllowedError(RobotError):
    """A command the client's role may not send, as the model's ``joined``
    lists them; nothing was sent."""


class RobotClosedError(RobotError, RuntimeError):
    """A call on a robot that is closed, or never connected: it has no native
    robot to call.

    Also a `RuntimeError`, which such a call raised before, so code that
    catches that keeps working. Its `status` is `REACTOR_ROBOT_NOT_CONNECTED`.
    """

    def __init__(self, message: str) -> None:
        super().__init__(_ffi.ROBOT_NOT_CONNECTED, message)


class CaptureSkippedError(RobotError):
    """A capture got no actions: the model answered a newer one first.

    In streamed mode the model steps on the newest observation it has, so a
    capture it never stepped on is answered by none. This is a normal outcome
    in streamed mode, not a failure: a robot that sends faster than the model
    steps sees it for most captures, and simply uses the newer actions.

    Its `status` is `REACTOR_ROBOT_OK`: the library reported no error.

    Attributes:
        capture_time_us: The stamp of the capture that got no actions.
        answered_capture_time_us: The stamp of the newer capture answered.
    """

    def __init__(self, capture_time_us: int, answered_capture_time_us: int) -> None:
        super().__init__(
            _ffi.ROBOT_OK,
            f"capture {capture_time_us} us was skipped: the model answered capture "
            f"{answered_capture_time_us} us first",
        )
        self.capture_time_us = capture_time_us
        self.answered_capture_time_us = answered_capture_time_us


class CaptureFailedError(RobotError):
    """A capture got no actions: the policy failed on the step that observed
    it. Its `status` is `REACTOR_ROBOT_CORE_ERROR`.

    Attributes:
        step: The step that failed, counted from 0 in the session.
        capture_time_us: The stamp of the capture.
        reason: The error the policy raised.
    """

    def __init__(self, step: int, capture_time_us: int, reason: str) -> None:
        super().__init__(
            _ffi.ROBOT_CORE_ERROR,
            f"the policy failed on step {step} (capture {capture_time_us} us): {reason}",
        )
        self.step = step
        self.capture_time_us = capture_time_us
        self.reason = reason


class CaptureOtherEpisodeError(RobotError):
    """A capture got no actions: the model answered it in an episode other
    than the one running, and the chunk was dropped, as every such chunk is.
    Its `status` is `REACTOR_ROBOT_OK`: the library reported no error.

    Attributes:
        capture_time_us: The stamp of the capture.
        episode_id: The episode the chunk was computed in, or None.
    """

    def __init__(self, capture_time_us: int, episode_id: int | None) -> None:
        super().__init__(
            _ffi.ROBOT_OK,
            f"the actions of capture {capture_time_us} us belong to episode "
            f"{episode_id!r}, not the one running",
        )
        self.capture_time_us = capture_time_us
        self.episode_id = episode_id


_ERRORS: dict[int, type[RobotError]] = {
    _ffi.ROBOT_INVALID_ARGUMENT: InvalidArgumentError,
    _ffi.ROBOT_NOT_CONNECTED: NotConnectedError,
    _ffi.ROBOT_UNKNOWN_CAMERA: UnknownCameraError,
    _ffi.ROBOT_UNKNOWN_TRACK: UnknownTrackError,
    _ffi.ROBOT_COMMAND_NOT_ALLOWED: CommandNotAllowedError,
}


def _lib() -> Any:
    lib = _ffi.get_robot_lib()
    if not _ffi.has_robot(lib):
        raise RuntimeError(
            "the loaded libreactor_robot has no robot functions; rebuild it with "
            "`cargo build -p reactor-robot-lib --release`"
        )
    return lib


def _check(lib: Any, status: int, error: ctypes.c_void_p) -> None:
    """Raise the error `status` stands for, with the message in `error`, and
    release that message."""
    message = ""
    if error.value:
        message = ctypes.string_at(error.value).decode("utf-8", "replace")
        lib.reactor_robot_free_string(error)
    if status == _ffi.ROBOT_OK:
        return
    raise _ERRORS.get(status, RobotError)(status, message or f"robot call failed ({status})")
