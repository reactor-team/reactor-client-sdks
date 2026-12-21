"""What an operator receives of a robot's session: the frames of a watched
camera's view, the actions joined to them, the stream `Operator.actions()`
hands those actions out through, and the frames on their way to
`Operator.on_frame`'s callback."""

from __future__ import annotations

import asyncio
import collections
import ctypes
import dataclasses
import logging
import threading
from collections.abc import Callable, Coroutine
from dataclasses import dataclass
from typing import Any

from reactor_sdk import _ffi

from ._actions import Actions


@dataclass(frozen=True)
class ViewFrame:
    """A frame of a watched output: a camera's view, in `OperatorActions` and
    as `Operator.on_frame` hands it over, or another output, from `on_frame`.

    Attributes:
        width: Width in pixels.
        height: Height in pixels.
        data: The pixels as the transport decoded them: BGRA, four bytes per
            pixel, rows top to bottom with no padding.
        capture_time_us: The stamp of the capture the frame shows, on the
            robot's clock. None, only from `on_frame`, for a frame that carries
            no stamp: one of an output that is no camera's view, or one the
            robot sent unstamped.
    """

    width: int
    height: int
    data: bytes
    capture_time_us: int | None

    @classmethod
    def _from_native(cls, raw: _ffi.ReactorViewFrame) -> ViewFrame:
        """Copy the borrowed native frame; a stamp of -1 is none."""
        size = int(raw.len)
        stamp = int(raw.capture_time_us)
        return cls(
            width=int(raw.width),
            height=int(raw.height),
            data=ctypes.string_at(raw.data, size) if size else b"",
            capture_time_us=None if stamp < 0 else stamp,
        )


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
            frames[f.track.decode("utf-8", "replace")] = ViewFrame._from_native(f)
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


_log = logging.getLogger("reactor_sdk.robot")

#: What `Operator.on_frame` accepts: a plain function, or an `async def` one
#: when the frames are delivered on an event loop. It gets the track, the
#: camera's name for a camera's view, then the frame.
FrameCallback = Callable[[str, ViewFrame], Coroutine[Any, Any, None] | None]


class _LatestFrames:
    """The frames on their way to `Operator.on_frame`'s callback.

    It holds the newest frame of each track that the callback has not had
    yet, and no other: a callback slower than the frames sees fewer frames,
    not older ones, and nothing piles up. The callback runs one call at a
    time: on its event loop, or on the thread that calls `dispatch`.
    """

    def __init__(self) -> None:
        self._lock = threading.Lock()
        # By track, in the order their newest frame arrived.
        self._waiting: dict[str, ViewFrame] = {}
        self._route: tuple[FrameCallback, asyncio.AbstractEventLoop | None] | None = None
        # The loop a drain is posted to or running on, if any.
        self._draining: asyncio.AbstractEventLoop | None = None
        # Whether a call of the callback runs, on whichever loop or thread: a
        # callback set again, for another loop, waits for it.
        self._calling = False
        self._closed = False
        # Held by the thread running dispatch(), so calls run one at a time.
        self._dispatching = threading.Lock()

    def set(self, route: tuple[FrameCallback, asyncio.AbstractEventLoop | None] | None) -> None:
        """Hand the frames to `route` from now on; None drops them, and those waiting."""
        with self._lock:
            self._route = route
            if route is None:
                self._waiting.clear()

    def put(self, track: str, frame: ViewFrame) -> None:
        """Keep `frame` as the newest of `track`, replacing one waiting; from
        the library's thread."""
        with self._lock:
            if self._closed or self._route is None:
                return
            self._waiting.pop(track, None)
            self._waiting[track] = frame
            loop = self._kick()
        if loop is not None:
            self._post(loop)

    def _kick(self) -> asyncio.AbstractEventLoop | None:
        """The loop to post a drain to, now that frames wait, if one is
        needed; under the lock.

        None while a call runs, wherever it runs: the call ends with
        `_done`, which kicks again.
        """
        route = self._route
        if self._closed or route is None or self._calling or not self._waiting:
            return None
        loop = route[1]
        if loop is None or self._draining is loop:
            return None
        self._draining = loop
        return loop

    def _post(self, loop: asyncio.AbstractEventLoop) -> None:
        try:
            loop.call_soon_threadsafe(self._start_drain, loop)
        except RuntimeError:
            _log.debug("a frame arrived after the event loop closed; dropping it")
            with self._lock:
                if self._draining is loop:
                    self._draining = None

    def _next(
        self, loop: asyncio.AbstractEventLoop | None
    ) -> tuple[FrameCallback, str, ViewFrame] | None:
        """The callback and the oldest frame waiting, if the route still
        delivers on `loop` and no other call runs, noting a call runs; under
        no lock."""
        with self._lock:
            route = self._route
            if (
                self._closed
                or self._calling
                or route is None
                or route[1] is not loop
                or not self._waiting
            ):
                return None
            track = next(iter(self._waiting))
            self._calling = True
            return route[0], track, self._waiting.pop(track)

    def _done(self) -> None:
        """A call returned: post a drain to the route's loop if frames wait."""
        with self._lock:
            self._calling = False
            loop = self._kick()
        if loop is not None:
            self._post(loop)

    def _start_drain(self, loop: asyncio.AbstractEventLoop) -> None:
        loop.create_task(self._drain(loop))

    async def _drain(self, loop: asyncio.AbstractEventLoop) -> None:
        try:
            while True:
                taken = self._next(loop)
                if taken is None:
                    return
                callback, track, frame = taken
                try:
                    result = callback(track, frame)
                    if asyncio.iscoroutine(result):
                        await result
                except Exception:
                    _log.exception("error in the frame callback %r", callback)
                finally:
                    self._done()
                # Let the loop run other work between two frames.
                await asyncio.sleep(0)
        finally:
            with self._lock:
                if self._draining is loop:
                    self._draining = None
                again = self._kick()
            if again is not None:
                self._post(again)

    def dispatch(self) -> int:
        """Run the callback, set without an event loop, on every frame
        waiting, on this thread; return how many it ran on. A call on an
        event loop that still runs, of a callback set before, is waited for:
        its frames stay for the next dispatch."""
        ran = 0
        with self._dispatching:
            while True:
                taken = self._next(None)
                if taken is None:
                    return ran
                callback, track, frame = taken
                try:
                    result = callback(track, frame)
                    if asyncio.iscoroutine(result):
                        result.close()
                        _log.error("async frame callback %r needs an event loop", callback)
                except Exception:
                    _log.exception("error in the frame callback %r", callback)
                finally:
                    self._done()
                ran += 1

    def close(self) -> None:
        """Drop every frame waiting; none is handed over from now on."""
        with self._lock:
            self._closed = True
            self._waiting.clear()
