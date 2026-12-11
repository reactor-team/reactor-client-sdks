"""What an operator receives of a robot's session: the frames of a watched
camera's view, the actions joined to them, and the stream
`Operator.actions()` hands those actions out through."""

from __future__ import annotations

import asyncio
import collections
import ctypes
import dataclasses
from collections.abc import Callable
from dataclasses import dataclass

from reactor_sdk import _ffi

from ._actions import Actions


@dataclass(frozen=True)
class ViewFrame:
    """A frame of a watched camera's view.

    Attributes:
        width: Width in pixels.
        height: Height in pixels.
        data: The pixels as the transport decoded them: BGRA, four bytes per
            pixel, rows top to bottom with no padding.
        capture_time_us: The stamp of the capture the frame shows, on the
            robot's clock.
    """

    width: int
    height: int
    data: bytes
    capture_time_us: int


@dataclass(frozen=True)
class OperatorActions(Actions):
    """A step's actions, as an operator receives them: joined to the frames of
    the capture the step observed.

    Every field of `Actions`, plus:

    Attributes:
        frames: The frame of each watched camera stamped with the
            observation's `capture_time_us`, by camera name.
        missing: The watched cameras with no frame of the observation, by
            name: its frame never arrived, was lost, or was older than the
            operator's frame window. Empty when every watched camera has its
            frame.
    """

    frames: dict[str, ViewFrame]
    missing: tuple[str, ...]

    @classmethod
    def _from_joined(cls, raw: _ffi.ReactorOperatorActions) -> OperatorActions:
        """Copy the borrowed native joined actions into Python values."""
        base = Actions._from_native(raw.actions)
        frames: dict[str, ViewFrame] = {}
        for i in range(int(raw.frame_count) if raw.frames else 0):
            f = raw.frames[i]
            size = int(f.len)
            frames[f.track.decode("utf-8", "replace")] = ViewFrame(
                width=int(f.width),
                height=int(f.height),
                data=ctypes.string_at(f.data, size) if size else b"",
                capture_time_us=int(f.capture_time_us),
            )
        missing = tuple(
            raw.missing[i].decode("utf-8", "replace")
            for i in range(int(raw.missing_count) if raw.missing else 0)
        )
        fields = {f.name: getattr(base, f.name) for f in dataclasses.fields(Actions)}
        return cls(**fields, frames=frames, missing=missing)


class _ActionsStream:
    """The async iterator `Operator.actions()` returns.

    Fed on its event loop, in the order the actions arrived; holds up to
    `maxsize` of them and drops the oldest when one more arrives.
    """

    def __init__(self, maxsize: int, detach: Callable[[_ActionsStream], None]) -> None:
        self._items: collections.deque[OperatorActions] = collections.deque(maxlen=maxsize)
        self._ready = asyncio.Event()
        self._closed = False
        self._detach = detach

    def _put(self, actions: OperatorActions) -> None:
        if not self._closed:
            self._items.append(actions)
            self._ready.set()

    def _close(self) -> None:
        self._closed = True
        self._ready.set()

    def __aiter__(self) -> _ActionsStream:
        return self

    async def __anext__(self) -> OperatorActions:
        while not self._items:
            if self._closed:
                raise StopAsyncIteration
            self._ready.clear()
            await self._ready.wait()
        return self._items.popleft()

    async def aclose(self) -> None:
        """Stop receiving actions; those held are dropped."""
        self._detach(self)
        self._items.clear()
        self._close()
