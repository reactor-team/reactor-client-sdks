"""The clients that join a robot's running session without stepping its
policy: `Participant`, which joins as any role the model declares, and
`Operator`, the ``operator`` role with the episode commands.

A participant watches what the model shows, receives each step's actions
joined to the frames they came from, and sends the commands its role may send.
An operator also follows, starts and ends the session's episodes.

A thin layer over the operator's C ABI in libreactor_robot, reached through
`reactor_robot._ffi`. The library is loaded on first use, not on import.
"""

from __future__ import annotations

import asyncio
import ctypes
import json
import logging
import threading
import weakref
from collections.abc import AsyncIterator, Callable, Coroutine, Iterable, Mapping
from typing import Any, Literal

from . import _ffi
from ._actions import _Dispatcher
from ._auth import DEFAULT_API_URL
from ._errors import RobotError, _check
from ._operator_episode import OperatorEpisode, _boundary, _ended, _EpisodesStream
from ._operator_stream import (
    FrameCallback,
    OperatorActions,
    ViewFrame,
    _ActionsStream,
    _LatestFrames,
)
from ._robot import _WEDGED, Episode, EpisodeEnded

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

#: How many actions one `Operator.actions()` iterator holds by default before
#: dropping the oldest.
DEFAULT_ACTIONS_QUEUE = 64


def _lib() -> Any:
    lib = _ffi.get_robot_lib()
    if not _ffi.has_operator(lib):
        raise RuntimeError(
            "the loaded libreactor_robot has no operator functions; rebuild it with "
            "`cargo build -p reactor-robot-lib --release`"
        )
    return lib


class Participant:
    """A client joined to the session a robot started, as a role the model
    declares that does not step the policy.

    The general way to join: the model's ``roles`` name what each role may
    do, and ``joined`` lists the commands it may send. A participant watches
    what the model shows, receives each step's actions joined to the frames
    they came from, and sends the commands of its role::

        viewer = Participant.connect(robot_session_id, token, role="viewer")
        viewer.watch(["scene"])  # resumes scene_view, nothing else
        viewer.on_actions(lambda a: print(a.step, sorted(a.frames)))
        print(viewer.commands)  # what the model's joined lists for "viewer"
        ...
        viewer.close()

    The role must not step (``step`` false in the model's ``joined``): the
    connect fails otherwise, whatever its name. A role that steps is a
    robot's: use `Robot` with its ``role``. For the ``operator`` role and its
    episode commands, use `Operator`.

    A model shows each camera it reads on an output of its own, the camera's
    view, named ``<camera>_view``. The runtime starts every output paused, and
    the participant resumes only what it watches.

    Each step's actions arrive as `OperatorActions`, joined to the frames of
    the capture the step observed: for each watched camera, the frame stamped
    with the actions' `capture_time_us`, if it is among that view's recent
    frames (`frame_window_ms`), is in `frames`; otherwise the camera is in
    `missing`.

    It sends the model's other commands with `send_command`: those the model's
    ``joined`` lists for its role, which `commands` holds.

    `on_frame` gets every frame of the watched views as it arrives, with the
    camera's name and the frame's capture stamp, to show the live cameras::

        viewer.on_frame(lambda camera, frame: show(camera, frame.data))

    Build one with `connect`; release it with `close()`, which leaves the
    session without ending it.
    """

    #: The role `connect` joins as when it is given none; None: the caller
    #: must name one.
    DEFAULT_ROLE: str | None = None

    def __init__(self, lib: Any, handle: int, role: str | None = None) -> None:
        """Wrap a participant `lib` connected. Use `connect`."""
        # The library the participant came from, kept so that releasing it
        # never depends on which library is loaded by then.
        self._lib = lib
        self._handle: int | None = handle
        self._role = role if role is not None else self.DEFAULT_ROLE
        self._lock = threading.Lock()
        self._watched: tuple[str, ...] = ()
        self._route: tuple[OperatorActionsCallback, asyncio.AbstractEventLoop | None] | None = None
        self._episode_route: tuple[EpisodeCallback, asyncio.AbstractEventLoop | None] | None = None
        # The actions and episode callbacks share one dispatcher, so that on
        # one thread, or one loop, they run in the order the model sent both;
        # close() drops what it still holds.
        self._calls = _Dispatcher()
        self._streams: weakref.WeakKeyDictionary[_ActionsStream, asyncio.AbstractEventLoop] = (
            weakref.WeakKeyDictionary()
        )
        weak = weakref.ref(self)

        def deliver(raw: Any, _user_data: Any) -> None:
            # On the library's thread: never raise into it.
            try:
                participant = weak()
                if participant is not None:
                    participant._deliver(OperatorActions._from_joined(raw.contents))
            except Exception:
                _log.exception("could not deliver actions")

        self._trampoline = _ffi.OPERATOR_ON_ACTIONS_FN(deliver)
        status = lib.reactor_operator_on_actions(ctypes.c_void_p(handle), self._trampoline, None)
        if status != _ffi.ROBOT_OK:
            raise RobotError(status, "could not set the actions callback")

        # The frame callback's trampoline, given to the library by the first
        # `on_frame`, and the frames on their way to the callback.
        self._frames = _LatestFrames()
        self._frame_trampoline: Any = None
        # The episode callback's trampoline, which `Operator` gives the library.
        self._episode_trampoline: Any = None

    @classmethod
    def connect(
        cls,
        session_id: str,
        token: str | None = None,
        *,
        role: str,
        api_url: str = DEFAULT_API_URL,
        local: bool = False,
        frame_window_ms: float | None = None,
    ) -> Participant:
        """Join the running session `session_id` as `role`. Blocks until the
        session is ready; from async code, run it with `asyncio.to_thread`.

        Nothing is watched yet: no media arrives before `watch`.

        Args:
            session_id: The session to join, the one the robot started.
            token: A JWT that authorizes joining the session. Not needed with
                `local`.
            role: The role to join as: one of the model's roles that does not
                step the policy.
            api_url: The API's base URL. Defaults to production.
            local: Talk to a local runtime's HTTP API, with no auth.
            frame_window_ms: How far back, in capture time, the frames of
                each watched view are kept to join actions to. None, the
                default, keeps two seconds.

        Raises:
            InvalidArgumentError: The configuration was refused.
            RobotError: The session is not found or not running, the model
                refused the role or lets it step, or the transport failed.
            TypeError: `role` is not a string.
            ValueError: `role` is empty.
        """
        if role is None:
            raise TypeError("Participant.connect() needs a role: the one to join the session as")
        return cls._connect(session_id, token, role, api_url, local, frame_window_ms)

    @classmethod
    def _connect(
        cls,
        session_id: str,
        token: str | None,
        role: str | None,
        api_url: str,
        local: bool,
        frame_window_ms: float | None,
    ) -> Any:
        """The connect of every subclass: `role` None leaves it to the
        library's default, the ``operator`` role."""
        if role is not None:
            if not isinstance(role, str):
                raise TypeError(f"role must be a str, not {type(role).__name__}")
            if not role:
                raise ValueError("role must not be empty")
        config: dict[str, Any] = {
            "api_url": api_url,
            "session_id": session_id,
            "jwt": token,
            "local": local,
        }
        if frame_window_ms is not None:
            config["frame_window_ms"] = frame_window_ms
        if role is not None:
            config["role"] = role
        lib = _lib()
        handle = ctypes.c_void_p()
        error = ctypes.c_void_p()
        status = lib.reactor_operator_connect(
            json.dumps(config).encode(), ctypes.byref(handle), ctypes.byref(error)
        )
        _check(lib, status, error)
        if not handle.value:
            raise RobotError(_ffi.ROBOT_CORE_ERROR, "connect returned no participant")
        return cls(lib, handle.value, role)

    @property
    def role(self) -> str | None:
        """The role the participant joined as."""
        return self._role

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
                lib.reactor_robot_free_string(watched)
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

    def on_frame(
        self,
        callback: FrameCallback | None,
        *,
        loop: asyncio.AbstractEventLoop | None = None,
    ) -> None:
        """Set the callback that receives the frames of the watched outputs,
        replacing the one before; None stops delivery and drops the frames
        waiting. Frames arriving while none is set are dropped.

        The callback gets the track, then the `ViewFrame`: for a camera's view,
        the camera's name and the frame with the capture stamp its metadata
        carries (None when it carries none); for any other output, its name and
        no stamp. An output not watched delivers nothing.

        It holds the newest frame of each track that the callback has not had
        yet, and no other, so a callback slower than the frames sees fewer
        frames, not older ones. Called with an event loop running, or with
        `loop`, it runs on that loop, and may be an `async def`. Otherwise it
        runs on whichever thread calls `dispatch`. Either way it runs one call at
        a time, never on the library's thread. An exception it raises is logged.

        Raises:
            RuntimeError: The operator is closed, or the loaded libreactor_robot
                has no operator frame callback.
        """
        if not _ffi.has_operator_frames(self._lib):
            raise RuntimeError(
                "on_frame(): the loaded libreactor_robot has no operator frame callback; "
                "rebuild it with `cargo build -p reactor-robot-lib --release`"
            )
        if callback is None:
            self._frames.set(None)
            return
        if loop is None:
            try:
                loop = asyncio.get_running_loop()
            except RuntimeError:
                loop = None
        with self._lock:
            if self._handle is None:
                raise RuntimeError("on_frame(): the operator is closed")
            if self._frame_trampoline is None:
                self._give_frame_trampoline(self._handle)
        self._frames.set((callback, loop))

    def _give_frame_trampoline(self, handle: int) -> None:
        """Hand the library the frame callback's trampoline; under `_lock`."""
        weak = weakref.ref(self)

        def deliver_frame(raw: Any, _user_data: Any) -> None:
            # On the library's frame thread: never raise into it.
            try:
                operator = weak()
                if operator is None or operator._frames._route is None:
                    return
                frame = raw.contents
                operator._frames.put(
                    frame.track.decode("utf-8", "replace"), ViewFrame._from_native(frame)
                )
            except Exception:
                _log.exception("could not deliver a frame")

        trampoline = _ffi.OPERATOR_ON_FRAME_FN(deliver_frame)
        status = self._lib.reactor_operator_on_frame(ctypes.c_void_p(handle), trampoline, None)
        if status != _ffi.ROBOT_OK:
            raise RobotError(status, "could not set the frame callback")
        self._frame_trampoline = trampoline

    def _require_commands(self, what: str) -> None:
        if not _ffi.has_operator_commands(self._lib):
            raise RuntimeError(
                f"{what}: the loaded libreactor_robot has no operator command functions; "
                "rebuild it with `cargo build -p reactor-robot-lib --release`"
            )

    @property
    def commands(self) -> tuple[str, ...]:
        """The commands `send_command` sends, as the model's ``joined`` lists
        them for the operator's role, in that order, without ``join``; empty
        once the operator left its session.

        Raises:
            RuntimeError: The operator is closed, or the loaded libreactor_robot
                has no operator command functions.
        """
        self._require_commands("commands")
        lib = self._lib
        listed = ctypes.c_void_p()
        error = ctypes.c_void_p()
        with self._lock:
            if self._handle is None:
                raise RuntimeError("commands: the operator is closed")
            status = lib.reactor_operator_commands(
                ctypes.c_void_p(self._handle), ctypes.byref(listed), ctypes.byref(error)
            )
        _check(lib, status, error)
        if not listed.value:
            return ()
        try:
            return tuple(json.loads(ctypes.string_at(listed.value)))
        finally:
            lib.reactor_robot_free_string(listed)

    def send_command(
        self, command: str, data: Mapping[str, Any] | None = None
    ) -> dict[str, Any] | None:
        """Send `command`, with `data`, to the model, and return its reply.

        Only the commands `commands` lists are sent, and never ``join``: the
        operator keeps its role for the whole connection. Blocks for a round
        trip to the model; from async code, run it with `asyncio.to_thread`.

        Args:
            command: The command's name, such as ``"set_task"``.
            data: Its fields, a JSON-serializable mapping; None sends ``{}``.

        Returns:
            The message the model answered with, ``{"type": ..., "data": ...}``;
            None when it took the command and answered with no message, as a
            generated ``set_<field>`` does.

        Raises:
            CommandNotAllowedError: The operator's role may not send
                `command`; nothing was sent.
            NotConnectedError: The operator left its session.
            InvalidArgumentError: `data` is not a JSON object.
            RobotError: The request failed, or the model refused the command;
                the message names the model's error code.
            TypeError: `data` is not JSON-serializable.
            RuntimeError: The operator is closed, or the loaded libreactor_robot
                has no operator command functions.
        """
        self._require_commands("send_command()")
        encoded = json.dumps(dict(data) if data is not None else {}).encode()
        lib = self._lib
        reply = ctypes.c_void_p()
        error = ctypes.c_void_p()
        with self._lock:
            if self._handle is None:
                raise RuntimeError("send_command(): the operator is closed")
            status = lib.reactor_operator_send_command(
                ctypes.c_void_p(self._handle),
                command.encode(),
                encoded,
                ctypes.byref(reply),
                ctypes.byref(error),
            )
        _check(lib, status, error)
        if not reply.value:
            return None
        try:
            answered: dict[str, Any] = json.loads(ctypes.string_at(reply.value))
            return answered
        finally:
            lib.reactor_robot_free_string(reply)

    def dispatch(self, timeout: float | None = 0.0) -> int:
        """Run the actions, episode and frame callbacks waiting for a thread,
        on this one.

        For a callback set without an event loop. Waits up to `timeout` seconds
        (None: for ever) for the first actions or episode call, then runs every
        one already waiting, in the order they arrived; then runs the frame
        callback on each frame waiting, without waiting for one. Returns how
        many calls ran.

        Threads calling it at once take turns: the callbacks run one at a time.
        Calls queued before `close()` never run.
        """
        return self._calls.dispatch(timeout) + self._frames.dispatch()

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
        self._route_call(self._route, actions)

    def _deliver_episode(self, boundary: Episode | EpisodeEnded) -> None:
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
        self._calls.post(callback, argument, loop)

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
        if handle is None:
            return
        # Actions queued for a thread or a loop and not run yet are dropped;
        # a callback already running finishes. Destroying the operator ends
        # its episode streams in the library, which wakes their iterators.
        self._calls.close()
        self._frames.close()
        if self._lib.reactor_operator_destroy(ctypes.c_void_p(handle)) != 0:
            # The library may still call them: keep them alive for good.
            _WEDGED.append(self._trampoline)
            if self._episode_trampoline is not None:
                _WEDGED.append(self._episode_trampoline)
            if self._frame_trampoline is not None:
                _WEDGED.append(self._frame_trampoline)
            _log.warning("participant closed while a delivery was still running")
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


class Operator(Participant):
    """An operator joined to the session a robot started: a `Participant`
    that joins as ``operator`` by default, and follows, starts and ends the
    session's episodes::

        op = Operator.connect(robot_session_id, token)
        op.watch(["scene"])  # resumes scene_view, nothing else
        async for a in op.actions():
            frame = a.frames.get("scene")  # the frame the step observed
        ...
        op.close()

    The operator follows the session's episodes: `on_episode` gets each start
    and end, in order with the actions, and `episodes()` hands over each
    episode with its actions. It may start an episode with `start_episode`,
    and end the one running with `end_episode`, saying how it turned out; the
    robot sees that end as it sees any other::

        op.start_episode(task="pick the cube")
        ...
        op.end_episode(result="success", detail="cube in the bin")

    It sends the model's other commands with `send_command`: those the model's
    ``joined`` lists for the operator's role, which `commands` holds, such as
    a policy's inputs (``set_<field>``) and ``set_policy_enabled``::

        op.send_command("set_policy_enabled", {"enabled": False})  # the robot holds

    Another role than ``operator`` is joined with ``role``; it must not step
    the policy, as for any `Participant`.

    Build one with `Operator.connect`; release it with `close()`, which leaves
    the session without ending it.
    """

    DEFAULT_ROLE = "operator"

    def __init__(self, lib: Any, handle: int, role: str | None = None) -> None:
        """Wrap an operator `lib` connected. Use `Operator.connect`."""
        super().__init__(lib, handle, role)
        weak = weakref.ref(self)

        def deliver_episode(raw: bytes, _user_data: Any) -> None:
            # On the library's thread, the one actions arrive on: never raise
            # into it.
            try:
                operator = weak()
                if operator is not None:
                    operator._deliver_episode(_boundary(raw))
            except Exception:
                _log.exception("could not deliver an episode boundary")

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
        role: str | None = None,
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
            role: The role to join as; None, the default, joins as
                ``operator``. Whatever its name, the model must not let it
                step the policy.
            api_url: The API's base URL. Defaults to production.
            local: Talk to a local runtime's HTTP API, with no auth.
            frame_window_ms: How far back, in capture time, the frames of
                each watched view are kept to join actions to. None, the
                default, keeps two seconds.

        Raises:
            InvalidArgumentError: The configuration was refused.
            RobotError: The session is not found or not running, the model
                refused the role or lets it step, or the transport failed.
            TypeError: `role` is not a string.
            ValueError: `role` is empty.
        """
        operator: Operator = cls._connect(session_id, token, role, api_url, local, frame_window_ms)
        return operator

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
            RuntimeError: The loaded libreactor_robot has no operator episode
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
                f"{what}: the loaded libreactor_robot has no operator episode functions; "
                "rebuild it with `cargo build -p reactor-robot-lib --release`"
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
            RuntimeError: The operator is closed, or the loaded libreactor_robot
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
            RuntimeError: The operator is closed, or the loaded libreactor_robot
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
            lib.reactor_robot_free_string(ended)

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
        iterator holds up to `maxsize` episodes not yet taken, too: when one
        more starts, the oldest episode not yet taken is discarded with its
        actions. Only the newest episode can still be running, so a discarded
        episode has always ended or been closed by the next start; the
        episode running and the episodes already taken are never discarded.
        The iterator ends once the operator is closed, and `aclose()` stops it
        earlier.

        Raises:
            RuntimeError: No event loop is running, or the loaded
                libreactor_robot has no operator episode functions.
            ValueError: `maxsize` is below one.
        """
        self._require_episodes("episodes()")
        if not _ffi.has_operator_episode_streams(self._lib):
            raise RuntimeError(
                "episodes(): the loaded libreactor_robot has no operator episode functions; "
                "rebuild it with `cargo build -p reactor-robot-lib --release`"
            )
        if maxsize < 1:
            raise ValueError("episodes(): maxsize must be at least 1")
        loop = asyncio.get_running_loop()
        # Under the lock, as close() releases the handle under it; a closed
        # operator gives a stream that has ended.
        with self._lock:
            return _EpisodesStream(self._lib, self._handle, maxsize, loop)
