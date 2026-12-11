"""The operator: joins a robot's running session, watches what the model
shows, receives each step's actions joined to the frames they came from, and
follows, starts and ends its episodes.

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
from collections.abc import AsyncIterator, Callable, Coroutine, Iterable, Mapping
from dataclasses import dataclass
from typing import Any, Literal

from reactor_sdk import _ffi
from reactor_sdk._auth import DEFAULT_API_URL

from ._robot import _WEDGED, Actions, Episode, EpisodeEnded, RobotError, _check

_log = logging.getLogger("reactor_robot")

#: What `Operator.on_actions` accepts: a plain function, or an `async def` one
#: when the actions are delivered on an event loop.
OperatorActionsCallback = Callable[["OperatorActions"], Coroutine[Any, Any, None] | None]

#: What `Operator.on_episode` accepts: a plain function, or an `async def` one
#: when the boundaries are delivered on an event loop. It gets an `Episode`
#: when one starts and an `EpisodeEnded` when one ends.
EpisodeCallback = Callable[[Episode | EpisodeEnded], Coroutine[Any, Any, None] | None]

#: How an episode turned out, as `Operator.end_episode` declares it.
EpisodeResult = Literal["success", "failure", "aborted"]

#: A callback waiting to run: the generation it was queued in, the callback,
#: and what it is called with.
_Call = tuple[int, Callable[[Any], Coroutine[Any, Any, None] | None], Any]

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


def _boundary(raw: bytes) -> Episode | EpisodeEnded:
    """The episode boundary the library hands over as JSON."""
    data = json.loads(raw)
    if data["type"] == "episode_started":
        return Episode(
            id=int(data["episode_id"]),
            task=data.get("task"),
            seed=None if data.get("seed") is None else int(data["seed"]),
            metadata=dict(data.get("metadata") or {}),
        )
    return _ended(data)


def _ended(data: Mapping[str, Any]) -> EpisodeEnded:
    return EpisodeEnded(
        id=int(data["episode_id"]),
        result=str(data["result"]),
        reason=data.get("reason"),
        detail=data.get("detail"),
        steps=int(data["steps"]),
        duration_ms=float(data["duration_ms"]),
    )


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


class OperatorEpisode:
    """One episode, as `Operator.episodes()` hands it over, with its actions.

    Iterate over it on the event loop of `episodes()` to get the actions of
    this episode, in the order they arrived; the iteration ends once the
    episode ended, with the actions that arrived before its end. Actions of
    the episode that arrive after its end are left out::

        async for ep in op.episodes():
            async for a in ep:
                ...
            print(ep.ended.result)

    It holds up to the `maxsize` of `episodes()` actions not yet taken, and
    drops the oldest when one more arrives.

    Attributes:
        episode: The episode, as the model announced its start.
    """

    def __init__(self, episode: Episode, maxsize: int) -> None:
        self.episode = episode
        self._ended: EpisodeEnded | None = None
        self._actions = _ActionsStream(maxsize, lambda _stream: None)

    @property
    def ended(self) -> EpisodeEnded | None:
        """How it ended, once the model announced it; None until then, and
        when the operator closed or the next episode started before its end
        was heard."""
        return self._ended

    def _end(self, ended: EpisodeEnded | None) -> None:
        self._ended = ended
        self._actions._close()

    def __aiter__(self) -> OperatorEpisode:
        return self

    async def __anext__(self) -> OperatorActions:
        return await self._actions.__anext__()

    def __repr__(self) -> str:
        return f"OperatorEpisode(episode={self.episode!r}, ended={self._ended!r})"


class _EpisodesStream:
    """The async iterator `Operator.episodes()` returns.

    Fed on its event loop, in the order the model sent boundaries and actions:
    each start makes an `OperatorEpisode`, the actions of the episode running
    go to it, and its end closes it.
    """

    def __init__(self, maxsize: int, detach: Callable[[_EpisodesStream], None]) -> None:
        self._maxsize = maxsize
        self._started: collections.deque[OperatorEpisode] = collections.deque()
        self._current: OperatorEpisode | None = None
        self._ready = asyncio.Event()
        self._closed = False
        self._detach = detach

    def _boundary(self, boundary: Episode | EpisodeEnded) -> None:
        if self._closed:
            return
        current = self._current
        if isinstance(boundary, Episode):
            if current is not None:
                current._end(None)
            self._current = OperatorEpisode(boundary, self._maxsize)
            self._started.append(self._current)
            self._ready.set()
        elif current is not None and current.episode.id == boundary.id:
            current._end(boundary)
            self._current = None

    def _put(self, actions: OperatorActions) -> None:
        current = self._current
        if current is not None and actions.episode_id == current.episode.id:
            current._actions._put(actions)

    def _close(self) -> None:
        self._closed = True
        if self._current is not None:
            self._current._end(None)
            self._current = None
        self._ready.set()

    def __aiter__(self) -> _EpisodesStream:
        return self

    async def __anext__(self) -> OperatorEpisode:
        while not self._started:
            if self._closed:
                raise StopAsyncIteration
            self._ready.clear()
            await self._ready.wait()
        return self._started.popleft()

    async def aclose(self) -> None:
        """Stop receiving episodes; the episode running stops receiving
        actions, and those not taken are dropped."""
        self._detach(self)
        self._started.clear()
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

    The operator follows the session's episodes: `on_episode` gets each start
    and end, in order with the actions, and `episodes()` hands over each
    episode with its actions. It may start an episode with `start_episode`,
    and end the one running with `end_episode`, saying how it turned out; the
    robot sees that end as it sees any other::

        op.start_episode(task="pick the cube")
        ...
        op.end_episode(result="success", detail="cube in the bin")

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
        self._episode_route: tuple[EpisodeCallback, asyncio.AbstractEventLoop | None] | None = None
        # Each queued call carries the generation it was queued in; close()
        # moves to the next, so nothing queued before it runs after it.
        self._generation = 0
        # The actions and episode callbacks share one queue, so that on one
        # thread, or one loop, they run in the order the model sent both.
        self._pending: queue.SimpleQueue[_Call] = queue.SimpleQueue()
        # Held by the thread running dispatch(), so callbacks run one at a time.
        self._dispatch_lock = threading.Lock()
        # Touched only on the loop the callback was set with.
        self._on_loop: collections.deque[_Call] = collections.deque()
        self._drain: asyncio.Task[None] | None = None
        self._streams: weakref.WeakKeyDictionary[_ActionsStream, asyncio.AbstractEventLoop] = (
            weakref.WeakKeyDictionary()
        )
        self._episode_streams: weakref.WeakKeyDictionary[
            _EpisodesStream, asyncio.AbstractEventLoop
        ] = weakref.WeakKeyDictionary()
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

        def deliver_episode(raw: bytes, _user_data: Any) -> None:
            # On the library's thread, the one actions arrive on: never raise
            # into it.
            try:
                operator = weak()
                if operator is not None:
                    operator._deliver_episode(_boundary(raw))
            except Exception:
                _log.exception("could not deliver an episode boundary")

        self._episode_trampoline: Any = None
        if _ffi.has_operator_episodes(lib):
            self._episode_trampoline = _ffi.OPERATOR_ON_EPISODE_FN(deliver_episode)
            status = lib.reactor_operator_on_episode(
                ctypes.c_void_p(handle), self._episode_trampoline, None
            )
            if status != _ffi.ROBOT_OK:
                raise RobotError(status, "could not set the episode callback")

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

    def on_episode(
        self,
        callback: EpisodeCallback | None,
        *,
        loop: asyncio.AbstractEventLoop | None = None,
    ) -> None:
        """Set the callback that receives each boundary of an episode,
        replacing the one before; None stops delivery. Boundaries arriving
        while none is set are dropped.

        The callback gets an `Episode` when one starts and an `EpisodeEnded`
        when one ends, on the same thread or loop as the `on_actions`
        callback. Boundaries and actions are delivered in the order received
        from the model: an episode's start comes before its first actions,
        but actions of an episode may still arrive after its end, so an
        `EpisodeEnded` is not the last thing heard of that episode. An
        operator that joins while an episode runs hears its end, not its
        start.

        Called with an event loop running, or with `loop`, it runs on that
        loop, and may be an `async def`. Otherwise it runs on whichever
        thread calls `dispatch`. An exception it raises is logged.

        Raises:
            RuntimeError: The loaded libreactor_ffi has no operator episode
                functions.
        """
        self._require_episodes("on_episode()")
        if callback is None:
            self._episode_route = None
            return
        if loop is None:
            try:
                loop = asyncio.get_running_loop()
            except RuntimeError:
                loop = None
        self._episode_route = (callback, loop)

    def _require_episodes(self, what: str) -> None:
        if self._episode_trampoline is None:
            raise RuntimeError(
                f"{what}: the loaded libreactor_ffi has no operator episode functions; "
                "rebuild it with `cargo build -p reactor-ffi --release`"
            )

    def start_episode(
        self,
        task: str | None = None,
        seed: int | None = None,
        metadata: Mapping[str, Any] | None = None,
    ) -> Episode:
        """Start an episode, and return it once the model announced it.

        Blocks for a round trip to the model; from async code, run it with
        `asyncio.to_thread`.

        Args:
            task: The task the policy is asked to perform; left out when None.
            seed: An integer seed; left out when None.
            metadata: A JSON-serializable mapping; left out when None.

        Raises:
            InvalidArgumentError: A field of the wrong type.
            NotConnectedError: The operator left its session.
            RobotError: The model refused: an episode already runs, or a field
                it cannot take; or the operator's role may not start episodes.
            TypeError: `metadata` is not JSON-serializable.
            RuntimeError: The operator is closed, or the loaded libreactor_ffi
                has no operator episode functions.
        """
        self._require_episodes("start_episode()")
        fields: dict[str, Any] = {}
        if task is not None:
            fields["task"] = task
        if seed is not None:
            fields["seed"] = seed
        if metadata is not None:
            fields["metadata"] = dict(metadata)
        start = json.dumps(fields).encode()
        lib = self._lib
        episode_id = ctypes.c_uint64()
        error = ctypes.c_void_p()
        with self._lock:
            if self._handle is None:
                raise RuntimeError("start_episode(): the operator is closed")
            status = lib.reactor_operator_start_episode(
                ctypes.c_void_p(self._handle), start, ctypes.byref(episode_id), ctypes.byref(error)
            )
        _check(lib, status, error)
        return Episode(
            id=int(episode_id.value),
            task=task,
            seed=seed,
            metadata=dict(metadata) if metadata is not None else {},
        )

    def end_episode(
        self,
        result: EpisodeResult | None = None,
        detail: str | None = None,
        *,
        episode_id: int | None = None,
    ) -> EpisodeEnded | None:
        """End the episode running, or only episode `episode_id`, with how it turned out.

        The robot sees the end as it sees any other: its `run_episode` returns
        with this result, and it plays no chunk of the episode after it.
        Blocks for a round trip to the model; from async code, run it with
        `asyncio.to_thread`.

        Args:
            result: ``"success"``, ``"failure"`` or ``"aborted"``; None, the
                default, declares nothing, and the model records ``aborted``.
            detail: Free text about the result, for a person to read; left
                out when None.
            episode_id: The episode to end: the model ends it only while it
                is the one running, never another that started since. None,
                the default, ends whichever runs.

        Returns:
            How the episode ended, as the model announced it; None when no
            episode ran, or `episode_id` was not the one running, and nothing
            ended.

        Raises:
            InvalidArgumentError: A result other than the three above, or a
                detail that is not a string.
            NotConnectedError: The operator left its session.
            RobotError: The model refused for another reason than no episode
                running, or the operator's role may not end episodes.
            RuntimeError: The operator is closed, or the loaded libreactor_ffi
                has no operator episode functions.
        """
        self._require_episodes("end_episode()")
        fields: dict[str, Any] = {}
        if result is not None:
            fields["result"] = result
        if detail is not None:
            fields["detail"] = detail
        if episode_id is not None:
            fields["episode_id"] = episode_id
        lib = self._lib
        ended = ctypes.c_void_p()
        error = ctypes.c_void_p()
        with self._lock:
            if self._handle is None:
                raise RuntimeError("end_episode(): the operator is closed")
            status = lib.reactor_operator_end_episode(
                ctypes.c_void_p(self._handle),
                json.dumps(fields).encode(),
                ctypes.byref(ended),
                ctypes.byref(error),
            )
        _check(lib, status, error)
        if not ended.value:
            return None
        try:
            return _ended(json.loads(ctypes.string_at(ended.value)))
        finally:
            lib.reactor_free_string(ended)

    def episodes(self, *, maxsize: int = DEFAULT_ACTIONS_QUEUE) -> AsyncIterator[OperatorEpisode]:
        """Iterate over the episodes that start from this call on, each with
        its actions, on the running event loop::

            async for ep in op.episodes():
                async for a in ep:  # until the episode ends
                    print(ep.episode.id, a.step)
                print(ep.ended.result)

        Each episode is handed over as it starts; iterating over it gives the
        actions computed in it, in the order they arrived, until its end,
        which is then in `OperatorEpisode.ended`. Actions of no episode whose
        start this iterator heard, such as those of an episode that ran when
        it was made, are left out. Each episode holds up to `maxsize` actions
        not yet taken, and drops the oldest when one more arrives. The
        iterator ends once the operator is closed, and `aclose()` stops it
        earlier.

        Raises:
            RuntimeError: No event loop is running, or the loaded
                libreactor_ffi has no operator episode functions.
            ValueError: `maxsize` is below one.
        """
        self._require_episodes("episodes()")
        if maxsize < 1:
            raise ValueError("episodes(): maxsize must be at least 1")
        loop = asyncio.get_running_loop()
        stream = _EpisodesStream(maxsize, self._detach_episodes)
        with self._lock:
            if self._handle is None:
                stream._close()
            else:
                self._episode_streams[stream] = loop
        return stream

    def _detach_episodes(self, stream: _EpisodesStream) -> None:
        with self._lock:
            self._episode_streams.pop(stream, None)

    def dispatch(self, timeout: float | None = 0.0) -> int:
        """Run the actions and episode callbacks waiting for a thread, on this
        one.

        For a callback set without an event loop. Waits up to `timeout` seconds
        (None: for ever) for the first, then runs every one already waiting,
        in the order they arrived, and returns how many ran.

        Threads calling it at once take turns: the callbacks run one at a time.
        Calls queued before `close()` never run.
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
                generation, callback, argument = item
                if generation == self._generation:
                    try:
                        result = callback(argument)
                        if asyncio.iscoroutine(result):
                            result.close()
                            _log.error("async callback %r needs an event loop", callback)
                    except Exception:
                        _log.exception("error in callback %r", callback)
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
            episode_streams = list(self._episode_streams.items())
        for stream, stream_loop in streams:
            try:
                stream_loop.call_soon_threadsafe(stream._put, actions)
            except RuntimeError:
                _log.debug("actions arrived after an iterator's event loop closed")
        for episodes, stream_loop in episode_streams:
            try:
                stream_loop.call_soon_threadsafe(episodes._put, actions)
            except RuntimeError:
                _log.debug("actions arrived after an iterator's event loop closed")
        self._route_call(self._route, actions)

    def _deliver_episode(self, boundary: Episode | EpisodeEnded) -> None:
        with self._lock:
            episode_streams = list(self._episode_streams.items())
        for episodes, stream_loop in episode_streams:
            try:
                stream_loop.call_soon_threadsafe(episodes._boundary, boundary)
            except RuntimeError:
                _log.debug("an episode boundary arrived after an iterator's event loop closed")
        self._route_call(self._episode_route, boundary)

    def _route_call(
        self,
        route: tuple[Callable[[Any], Coroutine[Any, Any, None] | None], Any] | None,
        argument: Any,
    ) -> None:
        """Hand `argument` to the callback of `route`, on its loop or for
        `dispatch`, behind every call queued before it there."""
        if route is None:
            return
        callback, loop = route
        generation = self._generation
        if loop is None:
            self._pending.put((generation, callback, argument))
            return
        try:
            loop.call_soon_threadsafe(self._enqueue_on_loop, generation, callback, argument)
        except RuntimeError:
            _log.debug("a callback's argument arrived after the event loop closed; dropping it")

    def _enqueue_on_loop(
        self,
        generation: int,
        callback: Callable[[Any], Coroutine[Any, Any, None] | None],
        argument: Any,
    ) -> None:
        """On the loop: queue the call for the one task that runs callbacks
        there, so an `async def` callback finishes before the next one starts."""
        if generation != self._generation:
            return
        self._on_loop.append((generation, callback, argument))
        if self._drain is None or self._drain.done():
            self._drain = asyncio.get_running_loop().create_task(self._drain_on_loop())

    async def _drain_on_loop(self) -> None:
        while self._on_loop:
            generation, callback, argument = self._on_loop.popleft()
            if generation != self._generation:
                continue
            try:
                result = callback(argument)
                if asyncio.iscoroutine(result):
                    await result
            except Exception:
                _log.exception("error in callback %r", callback)

    def close(self) -> None:
        """Leave the session and release the operator; the session goes on.
        Idempotent.

        Blocks while a delivery in flight returns, then while the operator
        leaves. Actions and episode boundaries queued for a callback and not
        run yet never run. Every `actions()` and `episodes()` iterator ends once
        it has handed out what it holds.
        """
        with self._lock:
            handle, self._handle = self._handle, None
            self._watched = ()
            streams = list(self._streams.items())
            self._streams.clear()
            episode_streams = list(self._episode_streams.items())
            self._episode_streams.clear()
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
            # The library may still call them: keep them alive for good.
            _WEDGED.append(self._trampoline)
            if self._episode_trampoline is not None:
                _WEDGED.append(self._episode_trampoline)
            _log.warning("operator closed while a delivery was still running")
        for stream, loop in streams:
            try:
                loop.call_soon_threadsafe(stream._close)
            except RuntimeError:
                stream._closed = True
        for episodes, loop in episode_streams:
            try:
                loop.call_soon_threadsafe(episodes._close)
            except RuntimeError:
                episodes._closed = True

    def __del__(self) -> None:
        try:
            self.close()
        except Exception:
            pass
