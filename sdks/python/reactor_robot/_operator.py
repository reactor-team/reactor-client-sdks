"""The operator: joins a robot's running session, watches what the model
shows, and receives each step's actions joined to the frames they came from.

A thin layer over the operator's C ABI in libreactor_ffi, reached through the
same ctypes bindings as `reactor_sdk`. The library is loaded on first use, not
on import.
"""

from __future__ import annotations

import asyncio
import collections
import ctypes
import dataclasses
import json
import logging
import queue
import threading
import weakref
from collections.abc import AsyncIterator, Callable, Coroutine, Iterable
from dataclasses import dataclass
from typing import Any

from reactor_sdk import _ffi
from reactor_sdk._auth import DEFAULT_API_URL

from ._robot import _WEDGED, Actions, RobotError, _check

_log = logging.getLogger("reactor_robot")

#: What `Operator.on_actions` accepts: a plain function, or an `async def` one
#: when the actions are delivered on an event loop.
OperatorActionsCallback = Callable[["OperatorActions"], Coroutine[Any, Any, None] | None]

#: How many actions one `Operator.actions()` iterator holds by default before
#: dropping the oldest.
DEFAULT_ACTIONS_QUEUE = 64


def _lib() -> Any:
    lib = _ffi.get_lib()
    if not _ffi.has_operator(lib):
        raise RuntimeError(
            "the loaded libreactor_ffi has no operator functions; rebuild it with "
            "`cargo build -p reactor-ffi --release`"
        )
    return lib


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


class Operator:
    """An operator joined to the session a robot started.

    A model shows each camera it reads on an output of its own, the camera's
    view, named ``<camera>_view``. The runtime starts every output paused, and
    the operator resumes only what it watches::

        op = Operator.connect(robot_session_id, token)
        op.watch(["scene"])  # resumes scene_view, nothing else
        async for a in op.actions():
            frame = a.frames.get("scene")  # the frame the step observed
        ...
        op.close()

    Each step's actions arrive as `OperatorActions`, joined to the frames of
    the capture the step observed: for each watched camera, the frame stamped
    with the actions' `capture_time_us`, if it is among that view's recent
    frames (`frame_window_ms`), is in `frames`; otherwise the camera is in
    `missing`.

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
        self._route: tuple[OperatorActionsCallback, asyncio.AbstractEventLoop | None] | None = None
        # Each queued actions carries the generation it was queued in; close()
        # moves to the next, so nothing queued before it runs after it.
        self._generation = 0
        self._pending: queue.SimpleQueue[tuple[int, OperatorActionsCallback, OperatorActions]] = (
            queue.SimpleQueue()
        )
        # Held by the thread running dispatch(), so callbacks run one at a time.
        self._dispatch_lock = threading.Lock()
        # Touched only on the loop the callback was set with.
        self._on_loop: collections.deque[tuple[int, OperatorActionsCallback, OperatorActions]] = (
            collections.deque()
        )
        self._drain: asyncio.Task[None] | None = None
        self._streams: weakref.WeakKeyDictionary[_ActionsStream, asyncio.AbstractEventLoop] = (
            weakref.WeakKeyDictionary()
        )
        weak = weakref.ref(self)

        def deliver(raw: Any, _user_data: Any) -> None:
            # On the library's thread: never raise into it.
            try:
                operator = weak()
                if operator is not None:
                    operator._deliver(OperatorActions._from_joined(raw.contents))
            except Exception:
                _log.exception("could not deliver actions")

        self._trampoline = _ffi.OPERATOR_ON_ACTIONS_FN(deliver)
        status = lib.reactor_operator_on_actions(ctypes.c_void_p(handle), self._trampoline, None)
        if status != _ffi.ROBOT_OK:
            raise RobotError(status, "could not set the actions callback")

    @classmethod
    def connect(
        cls,
        session_id: str,
        token: str | None = None,
        *,
        api_url: str = DEFAULT_API_URL,
        local: bool = False,
        frame_window_ms: float | None = None,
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
            frame_window_ms: How far back, in capture time, the frames of
                each watched view are kept to join actions to. None, the
                default, keeps two seconds.

        Raises:
            InvalidArgumentError: The configuration was refused.
            RobotError: The session is not found or not running, or the
                transport failed.
        """
        config: dict[str, Any] = {
            "api_url": api_url,
            "session_id": session_id,
            "jwt": token,
            "local": local,
        }
        if frame_window_ms is not None:
            config["frame_window_ms"] = frame_window_ms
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

    def on_actions(
        self,
        callback: OperatorActionsCallback | None,
        *,
        loop: asyncio.AbstractEventLoop | None = None,
    ) -> None:
        """Set the callback that receives the joined actions, replacing the one
        before; None stops delivery. Actions arriving while none is set are
        dropped.

        The callback never runs on the library's thread. Called with an event
        loop running, or with `loop`, it runs on that loop, and may be an
        `async def`. Otherwise it runs on whichever thread calls `dispatch`.
        Either way it gets the actions once each, in the order they arrived,
        one call at a time. An exception it raises is logged.
        """
        if callback is None:
            self._route = None
            return
        if loop is None:
            try:
                loop = asyncio.get_running_loop()
            except RuntimeError:
                loop = None
        self._route = (callback, loop)

    def dispatch(self, timeout: float | None = 0.0) -> int:
        """Run the actions callbacks waiting for a thread, on this one.

        For a callback set without an event loop. Waits up to `timeout` seconds
        (None: for ever) for the first actions, then runs every one already
        waiting, and returns how many ran.

        Threads calling it at once take turns: the callbacks run one at a time,
        in the order the actions arrived in. Actions queued before `close()`
        never run.
        """
        with self._dispatch_lock:
            ran = 0
            try:
                if timeout == 0:
                    item = self._pending.get_nowait()
                else:
                    item = self._pending.get(timeout=timeout)
            except queue.Empty:
                return 0
            while True:
                generation, callback, actions = item
                if generation == self._generation:
                    try:
                        result = callback(actions)
                        if asyncio.iscoroutine(result):
                            result.close()
                            _log.error("async actions callback %r needs an event loop", callback)
                    except Exception:
                        _log.exception("error in actions callback %r", callback)
                    ran += 1
                try:
                    item = self._pending.get_nowait()
                except queue.Empty:
                    return ran

    def actions(self, *, maxsize: int = DEFAULT_ACTIONS_QUEUE) -> AsyncIterator[OperatorActions]:
        """Iterate over the joined actions on the running event loop::

            async for a in op.actions():
                print(a.step, sorted(a.frames), a.missing)

        Each iterator gets every actions that arrives from this call on, in
        the order they arrived, alongside the `on_actions` callback and any
        other iterator. It holds up to `maxsize` not yet taken and drops the
        oldest when one more arrives. It ends once the operator is closed, and
        `aclose()` stops it earlier.

        Raises:
            RuntimeError: No event loop is running.
            ValueError: `maxsize` is below one.
        """
        if maxsize < 1:
            raise ValueError("actions(): maxsize must be at least 1")
        loop = asyncio.get_running_loop()
        stream = _ActionsStream(maxsize, self._detach)
        with self._lock:
            if self._handle is None:
                stream._close()
            else:
                self._streams[stream] = loop
        return stream

    def _detach(self, stream: _ActionsStream) -> None:
        with self._lock:
            self._streams.pop(stream, None)

    def _deliver(self, actions: OperatorActions) -> None:
        with self._lock:
            streams = list(self._streams.items())
        for stream, stream_loop in streams:
            try:
                stream_loop.call_soon_threadsafe(stream._put, actions)
            except RuntimeError:
                _log.debug("actions arrived after an iterator's event loop closed")
        route = self._route
        if route is None:
            return
        callback, loop = route
        generation = self._generation
        if loop is None:
            self._pending.put((generation, callback, actions))
            return
        try:
            loop.call_soon_threadsafe(self._enqueue_on_loop, generation, callback, actions)
        except RuntimeError:
            _log.debug("actions arrived after the event loop closed; dropping them")

    def _enqueue_on_loop(
        self, generation: int, callback: OperatorActionsCallback, actions: OperatorActions
    ) -> None:
        """On the loop: queue the actions for the one task that runs callbacks
        there, so an `async def` callback finishes before the next one starts."""
        if generation != self._generation:
            return
        self._on_loop.append((generation, callback, actions))
        if self._drain is None or self._drain.done():
            self._drain = asyncio.get_running_loop().create_task(self._drain_on_loop())

    async def _drain_on_loop(self) -> None:
        while self._on_loop:
            generation, callback, actions = self._on_loop.popleft()
            if generation != self._generation:
                continue
            try:
                result = callback(actions)
                if asyncio.iscoroutine(result):
                    await result
            except Exception:
                _log.exception("error in actions callback %r", callback)

    def close(self) -> None:
        """Leave the session and release the operator; the session goes on.
        Idempotent.

        Blocks while an actions delivery in flight returns, then while the
        operator leaves. Actions queued for a callback and not run yet never
        run. Every `actions()` iterator ends once it has handed
        out what it holds.
        """
        with self._lock:
            handle, self._handle = self._handle, None
            self._watched = ()
            streams = list(self._streams.items())
            self._streams.clear()
        if handle is None:
            return
        # Actions queued for a thread or a loop and not run yet are dropped;
        # a callback already running finishes.
        self._generation += 1
        while True:
            try:
                self._pending.get_nowait()
            except queue.Empty:
                break
        if self._lib.reactor_operator_destroy(ctypes.c_void_p(handle)) != 0:
            # The library may still call it: keep it alive for good.
            _WEDGED.append(self._trampoline)
            _log.warning("operator closed while an actions delivery was still running")
        for stream, loop in streams:
            try:
                loop.call_soon_threadsafe(stream._close)
            except RuntimeError:
                stream._closed = True

    def __del__(self) -> None:
        try:
            self.close()
        except Exception:
            pass
