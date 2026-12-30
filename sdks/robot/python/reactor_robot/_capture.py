"""One observation of the robot under one stamp: the `Capture` a robot fills
with frames and its state, and hands to `Robot.send`."""

from __future__ import annotations

import ctypes
import json
from collections.abc import Mapping
from typing import TYPE_CHECKING, Any

from . import _ffi
from ._errors import _check

if TYPE_CHECKING:
    from ._robot import Robot


def _image_bytes(image: Any, width: int | None, height: int | None) -> tuple[Any, int, int, int]:
    """The pointer argument, length, width and height of an RGB8 image.

    Copies nothing when `image` is `bytes` or a writable buffer; the library
    copies it once.
    """
    view = memoryview(image)
    if not view.c_contiguous:
        raise ValueError("frame image must be C-contiguous")
    if view.itemsize != 1:
        raise TypeError(f"frame image must hold bytes (uint8), not items of {view.itemsize}")
    if width is None and height is None:
        shape = getattr(image, "shape", None)
        if shape is None or len(shape) != 3 or shape[2] != 3:
            raise ValueError("pass width and height, or an image of shape (height, width, 3)")
        height, width = int(shape[0]), int(shape[1])
    elif width is None or height is None:
        raise ValueError("pass both width and height, or neither")
    flat = view.cast("B") if view.ndim != 1 or view.format != "B" else view
    size = flat.nbytes
    if size == 0:
        data: Any = None
    elif isinstance(image, bytes):
        data = image
    elif flat.readonly:
        data = (ctypes.c_uint8 * size).from_buffer_copy(flat)
    else:
        data = (ctypes.c_uint8 * size).from_buffer(flat)
    return data, size, width, height


class Capture:
    """One observation of the robot, under one stamp.

    Created by `Robot.capture`, which reads the robot's clock once: every frame
    and the state added carry that stamp, `capture_time_us`. Fill it, then hand
    it to `Robot.send`, inside or after a ``with`` block::

        with robot.capture() as cap:
            cap.frame("scene", image)
            cap.state({"joints": joints})
            robot.send(cap)

    Leaving the ``with`` block closes the capture to further frames and state;
    leaving it on an exception, or `close()`, releases one not sent. A capture
    is not safe to fill from two threads at once.

    A stepped robot may also give a camera's past frames, each under its own
    stamp, to a model that observes a history::

        with robot.capture() as cap:
            for i, image in enumerate(reversed(seen)):    # newest first
                cap.frame("scene", image, capture_time_us=cap.capture_time_us - i * period_us)
            cap.state({"joints": joints})
            robot.send(cap)

    The robot's clock starts with the process, and no stamp may be negative.
    """

    def __init__(self, robot: Robot, ptr: int) -> None:
        self._robot = robot
        # The library the capture came from, kept so that releasing it never
        # depends on which library is loaded by then.
        self._lib = robot._lib
        self._ptr: int | None = ptr
        self._sealed = False
        self._sent = False
        self.capture_time_us: int = int(self._lib.reactor_capture_time_us(ctypes.c_void_p(ptr)))

    def __enter__(self) -> Capture:
        return self

    def __exit__(self, exc_type: Any, exc: Any, tb: Any) -> None:
        if exc_type is not None:
            self.close()
        else:
            self._sealed = True

    def __del__(self) -> None:
        try:
            self.close()
        except Exception:
            pass

    @property
    def sent(self) -> bool:
        """Whether `Robot.send` took this capture."""
        return self._sent

    def _open(self, what: str) -> int:
        if self._ptr is None:
            raise RuntimeError(f"{what}: the capture was already sent or released")
        if self._sealed:
            raise RuntimeError(f"{what}: the capture's with block is over")
        return self._ptr

    def frame(
        self,
        track: str,
        image: Any,
        *,
        width: int | None = None,
        height: int | None = None,
        capture_time_us: int | None = None,
    ) -> None:
        """Add the frame of camera `track`.

        Args:
            track: The camera's track name, a video input of the model.
            image: RGB8 pixels: an array of shape ``(height, width, 3)`` of
                uint8, or any bytes-like object with `width` and `height`.
                Copied once before this returns, so the buffer may be reused.
            width: Pixels per row, when `image` carries no shape.
            height: Rows, when `image` carries no shape.
            capture_time_us: A stamp on the robot's clock (`now_us`) instead
                of the capture's: a hardware stamp, or that of a past frame of
                the camera, which only a stepped robot sends.

        Raises:
            InvalidArgumentError: An empty image, a buffer whose size is not
                ``width * height * 3``, a negative stamp, or a second frame for
                the same track and stamp. The capture is then unchanged.
            ValueError: The image is not contiguous, or its size is unknown.
            RuntimeError: The capture was sent, released or closed.
        """
        ptr = self._open("frame()")
        data, size, w, h = _image_bytes(image, width, height)
        stamp = ctypes.c_int64(capture_time_us) if capture_time_us is not None else None
        lib = self._lib
        error = ctypes.c_void_p()
        status = lib.reactor_capture_frame(
            ctypes.c_void_p(ptr),
            track.encode(),
            ctypes.c_uint32(_ffi.PIXEL_FORMAT_RGB8),
            ctypes.c_uint32(w),
            ctypes.c_uint32(h),
            data,
            ctypes.c_size_t(size),
            ctypes.byref(stamp) if stamp is not None else None,
            ctypes.byref(error),
        )
        _check(lib, status, error)

    def state(self, state: Mapping[str, Any]) -> None:
        """Set the robot's state, replacing any set before.

        Args:
            state: A JSON-serializable mapping, with the keys the model
                reads; it carries the capture's stamp.

        Raises:
            InvalidArgumentError: The state is not a JSON object.
            TypeError: The state is not JSON-serializable.
            RuntimeError: The capture was sent, released or closed.
        """
        ptr = self._open("state()")
        lib = self._lib
        error = ctypes.c_void_p()
        status = lib.reactor_capture_state_json(
            ctypes.c_void_p(ptr), json.dumps(state).encode(), ctypes.byref(error)
        )
        _check(lib, status, error)

    def close(self) -> None:
        """Release the capture if it was not sent. Idempotent."""
        ptr, self._ptr = self._ptr, None
        if ptr is not None:
            self._lib.reactor_capture_free(ctypes.c_void_p(ptr))

    def _take(self) -> int:
        """Hand the native capture over to a send, which consumes it."""
        if self._ptr is None:
            raise RuntimeError("send(): the capture was already sent or released")
        ptr, self._ptr = self._ptr, None
        self._sent = True
        return ptr
