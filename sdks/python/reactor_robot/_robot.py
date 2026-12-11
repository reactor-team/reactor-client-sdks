"""The robot: a connection to a policy model, its captures, and its actions.

Everything here is a thin layer over the robot's C ABI in libreactor_ffi,
reached through the same ctypes bindings as `reactor_sdk`. The library is
loaded on first use, not on import.
"""

from __future__ import annotations

import asyncio
import collections
import concurrent.futures
import ctypes
import json
import logging
import queue
import threading
import weakref
from collections.abc import Callable, Coroutine, Mapping, Sequence
from dataclasses import dataclass, field
from pathlib import Path
from typing import Any, Generic, Literal, TypeVar

from reactor_sdk import _ffi
from reactor_sdk._auth import DEFAULT_API_URL, fetch_jwt
from reactor_sdk.client import LOCAL_API_URL

_log = logging.getLogger("reactor_robot")

#: What `on_actions` accepts: a plain function, or an `async def` one when the
#: actions are delivered on an event loop.
ActionsCallback = Callable[["Actions"], Coroutine[Any, Any, None] | None]

#: What `Robot.camera` reads a camera with, at each tick of `Robot.run`: a
#: function of no argument that returns the camera's newest RGB8 frame, an
#: array of shape ``(height, width, 3)`` of uint8, or None when it has none.
CameraReader = Callable[[], Any]

#: What `Robot.execute` plays each row with, when it is due.
RowCallback = Callable[["ActionRow"], Any]

#: What `Robot.on_hold` hears each hold with: a plain function, or an
#: `async def` one when holds are delivered on an event loop.
HoldCallback = Callable[["Hold"], Coroutine[Any, Any, None] | None]

#: What `Robot.on_connection` hears each step of the connection with: a plain
#: function, or an `async def` one when delivered on an event loop.
ConnectionCallback = Callable[["ConnectionEvent"], Coroutine[Any, Any, None] | None]

#: What `Robot.state` reads the robot's state with, at each tick of
#: `Robot.run`: a function of no argument that returns a JSON-serializable
#: mapping, or None when it has none.
StateReader = Callable[[], "Mapping[str, Any] | None"]

R = TypeVar("R", bound=Callable[..., Any])

T = TypeVar("T")

#: Actions trampolines whose robot could not be destroyed cleanly: the library
#: may still call them, so they are kept alive for the life of the process.
_WEDGED: list[Any] = []

#: Stands for an argument not given, where None means something.
_UNSET: Any = object()

#: How long `Robot.run` waits for actions to dispatch before it looks at the
#: run again, in seconds.
_RUN_POLL_S = 0.05

#: How long the set thread waits on a set before it looks whether the robot
#: closed meanwhile, in milliseconds.
_SET_POLL_MS = 100

#: Ends the set thread, queued behind the sets before it.
_STOP_SETS: Any = object()


# ---------------------------------------------------------------------------
# Errors
# ---------------------------------------------------------------------------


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


class CaptureSkippedError(Exception):
    """A capture got no actions: the model answered a newer one first.

    In streamed mode the model steps on the newest observation it has, so a
    capture it never stepped on is answered by none.

    Attributes:
        capture_time_us: The stamp of the capture that got no actions.
        answered_capture_time_us: The stamp of the newer capture answered.
    """

    def __init__(self, capture_time_us: int, answered_capture_time_us: int) -> None:
        super().__init__(
            f"capture {capture_time_us} us was skipped: the model answered capture "
            f"{answered_capture_time_us} us first"
        )
        self.capture_time_us = capture_time_us
        self.answered_capture_time_us = answered_capture_time_us


class CaptureFailedError(Exception):
    """A capture got no actions: the policy failed on the step that observed
    it.

    Attributes:
        step: The step that failed, counted from 0 in the session.
        capture_time_us: The stamp of the capture.
        reason: The error the policy raised.
    """

    def __init__(self, step: int, capture_time_us: int, reason: str) -> None:
        super().__init__(
            f"the policy failed on step {step} (capture {capture_time_us} us): {reason}"
        )
        self.step = step
        self.capture_time_us = capture_time_us
        self.reason = reason


class CaptureOtherEpisodeError(Exception):
    """A capture got no actions: the model answered it in an episode other
    than the one running, and the chunk was dropped, as every such chunk is.

    Attributes:
        capture_time_us: The stamp of the capture.
        episode_id: The episode the chunk was computed in, or None.
    """

    def __init__(self, capture_time_us: int, episode_id: int | None) -> None:
        super().__init__(
            f"the actions of capture {capture_time_us} us belong to episode "
            f"{episode_id!r}, not the one running"
        )
        self.capture_time_us = capture_time_us
        self.episode_id = episode_id


_ERRORS: dict[int, type[RobotError]] = {
    _ffi.ROBOT_INVALID_ARGUMENT: InvalidArgumentError,
    _ffi.ROBOT_NOT_CONNECTED: NotConnectedError,
    _ffi.ROBOT_UNKNOWN_CAMERA: UnknownCameraError,
    _ffi.ROBOT_UNKNOWN_TRACK: UnknownTrackError,
}


def _lib() -> Any:
    lib = _ffi.get_lib()
    if not _ffi.has_robot(lib):
        raise RuntimeError(
            "the loaded libreactor_ffi has no robot functions; rebuild it with "
            "`cargo build -p reactor-ffi --release`"
        )
    return lib


def _check(lib: Any, status: int, error: ctypes.c_void_p) -> None:
    """Raise the error `status` stands for, with the message in `error`, and
    release that message."""
    message = ""
    if error.value:
        message = ctypes.string_at(error.value).decode("utf-8", "replace")
        lib.reactor_free_string(error)
    if status == _ffi.ROBOT_OK:
        return
    raise _ERRORS.get(status, RobotError)(status, message or f"robot call failed ({status})")


def _check_hz(hz: float | None) -> float | None:
    """`hz` when it is a rate above zero, or None."""
    if hz is None:
        return None
    if not (isinstance(hz, int | float) and hz > 0 and hz != float("inf")):
        raise InvalidArgumentError(
            _ffi.ROBOT_INVALID_ARGUMENT, f"hz must be a rate above zero, got {hz!r}"
        )
    return float(hz)


def now_us() -> int:
    """Microseconds on the robot's clock: monotonic, never negative, one clock
    per process.

    Every capture is stamped from it. A hardware stamp passed to
    `Capture.frame` must be on this clock.
    """
    return int(_lib().reactor_robot_clock_now_us())


# ---------------------------------------------------------------------------
# Futures
# ---------------------------------------------------------------------------


class RobotFuture(Generic[T]):
    """The result of a call that goes over the network, running on its own.

    One rule for every such call: it returns a future that is both awaitable
    and blocking, so no call has a ``_blocking`` or ``_async`` twin::

        robot = Robot("my-policy", api_key="...").connect().result(timeout=30)

        robot = await Robot("my-policy", api_key="...").connect()

    `result` blocks the calling thread; awaiting never blocks the event loop.
    `done` tells whether it finished, and `cancel` stops the work. The outcome
    may be read any number of times.
    """

    def __init__(self) -> None:
        self._future: concurrent.futures.Future[T] = concurrent.futures.Future()
        self._lock = threading.Lock()
        self._stop: Callable[[], None] | None = None
        self._stopped = False

    def result(self, timeout: float | None = None) -> T:
        """Wait for the work to finish, for at most `timeout` seconds (None:
        for as long as it takes), and return its value.

        Raises:
            TimeoutError: It did not finish in time
                (`concurrent.futures.TimeoutError`); it goes on, to be waited
                on again or cancelled.
            concurrent.futures.CancelledError: It was cancelled.
            Exception: The error the work failed with.
        """
        return self._future.result(timeout)

    def done(self) -> bool:
        """Whether the work finished: with a value, an error, or cancelled."""
        return self._future.done()

    def cancelled(self) -> bool:
        """Whether the work was cancelled before it finished."""
        return self._future.cancelled()

    def cancel(self) -> bool:
        """Stop the work, and return whether it was still running.

        The future is cancelled at once, so `result` raises
        `concurrent.futures.CancelledError`; the work stops in the background,
        undoing what it started. A work that already finished keeps its
        outcome, and False is returned.
        """
        with self._lock:
            if self._future.done():
                return False
            self._stopped = True
            if self._stop is not None:
                self._stop()
            return self._future.cancel()

    def __await__(self) -> Any:
        return self._wait().__await__()

    async def _wait(self) -> T:
        try:
            # Shielded, so the task awaiting it being cancelled goes through
            # `cancel`, which stops the work, rather than only marking it.
            return await asyncio.shield(asyncio.wrap_future(self._future))
        except asyncio.CancelledError:
            self.cancel()
            raise

    def _on_cancel(self, stop: Callable[[], None] | None) -> None:
        """Set what stops the work, called under the future's lock; at once
        when it was already cancelled. None, before the work releases what
        `stop` touches."""
        with self._lock:
            self._stop = stop
            if stop is not None and self._stopped:
                stop()

    def _resolve(self, value: T) -> bool:
        """Finish with `value`; False when it was cancelled first."""
        with self._lock:
            if self._future.done():
                return False
            self._future.set_result(value)
            return True

    def _fail(self, error: BaseException) -> None:
        with self._lock:
            if not self._future.done():
                self._future.set_exception(error)

    def __repr__(self) -> str:
        if self._future.cancelled():
            state = "cancelled"
        elif self._future.done():
            state = "done"
        else:
            state = "running"
        return f"<RobotFuture {state}>"


# ---------------------------------------------------------------------------
# Actions
# ---------------------------------------------------------------------------


@dataclass(frozen=True)
class Actions:
    """The actions the policy computed for one step.

    Attributes:
        step: The step that computed them, counted from 0 in the session.
        capture_time_us: The stamp of the capture the step observed, exactly
            as the robot sent it.
        chunk: The actions, one row per action and one value per column; at
            least one row and one column.
        dt_ms: Milliseconds between two consecutive rows; above zero.
        names: The name of each column, or None when the policy left them
            unnamed.
        extra: Anything else the policy returned; empty when nothing.
        generate_ms: Milliseconds the policy took to compute the chunk.
        observation_age_ms: Milliseconds from the runtime receiving the capture
            to sending the chunk.
        episode_id: The episode the step ran in, numbered from 1 in the
            session as `Episode.id` is, or None from a model that runs no
            episodes. The robot never hands on a chunk of an episode other
            than the one running.
    """

    step: int
    capture_time_us: int
    chunk: tuple[tuple[float, ...], ...]
    dt_ms: float
    names: tuple[str, ...] | None
    extra: dict[str, Any]
    generate_ms: float
    observation_age_ms: float
    episode_id: int | None

    @property
    def shape(self) -> tuple[int, int]:
        """`(rows, columns)` of the chunk."""
        return (len(self.chunk), len(self.chunk[0]) if self.chunk else 0)

    @classmethod
    def _from_native(cls, raw: _ffi.ReactorRobotActions) -> Actions:
        """Copy the borrowed native actions into Python values."""
        rows, columns = int(raw.rows), int(raw.columns)
        flat = raw.chunk[: rows * columns] if raw.chunk else []
        chunk = tuple(tuple(flat[r * columns : (r + 1) * columns]) for r in range(rows))
        names = (
            tuple(raw.names[i].decode("utf-8", "replace") for i in range(columns))
            if raw.names
            else None
        )
        extra = json.loads(raw.extra_json) if raw.extra_json else {}
        return cls(
            step=int(raw.step),
            capture_time_us=int(raw.capture_time_us),
            chunk=chunk,
            dt_ms=float(raw.dt_ms),
            names=names,
            extra=extra,
            generate_ms=float(raw.generate_ms),
            observation_age_ms=float(raw.observation_age_ms),
            episode_id=int(raw.episode_id) or None,
        )


@dataclass(frozen=True)
class ActionRow:
    """One row of a chunk, handed to `Robot.execute` when it is due.

    Attributes:
        step: The step of the chunk, counted from 0 in the session.
        index: The row's index in its chunk, from 0.
        rows: How many rows the chunk has.
        values: The row's values, one per column.
        due_us: When the row is due, in microseconds on the robot's clock
            (`now_us`): the chunk's `capture_time_us` plus ``index * dt_ms``.
        capture_time_us: The stamp of the capture the chunk's step observed.
        dt_ms: Milliseconds between two consecutive rows.
        episode_id: The episode the step ran in, or None from a model that
            runs no episodes.
    """

    step: int
    index: int
    rows: int
    values: tuple[float, ...]
    due_us: int
    capture_time_us: int
    dt_ms: float
    episode_id: int | None

    @property
    def last(self) -> bool:
        """Whether this is the chunk's last row."""
        return self.index + 1 == self.rows

    @classmethod
    def _from_native(cls, raw: _ffi.ReactorRobotActionRow) -> ActionRow:
        columns = int(raw.columns)
        values = tuple(raw.values[:columns]) if raw.values else ()
        return cls(
            step=int(raw.step),
            index=int(raw.index),
            rows=int(raw.rows),
            values=values,
            due_us=int(raw.due_us),
            capture_time_us=int(raw.capture_time_us),
            dt_ms=float(raw.dt_ms),
            episode_id=int(raw.episode_id) or None,
        )


def _text(raw: bytes | None) -> str | None:
    return None if raw is None else raw.decode("utf-8", "replace")


@dataclass(frozen=True)
class Hold:
    """A time the robot is left without fresh actions, as it started.

    Attributes:
        reason: Why: ``"no_actions"`` (no chunk within `action_timeout_ms`),
            ``"actions_failed"`` (the policy failed on a step),
            ``"disconnected"`` (the session stopped being ready),
            ``"episode_ended"`` (the running episode ended) or
            ``"policy_disabled"`` (an operator turned the policy off).
        since_us: When it started, in microseconds on the robot's clock.
        last_step: The step of the newest chunk handed on in the connection
            before the hold, or None when none was.
        detail: What the reason came with, for a person to read, or None.
    """

    reason: str
    since_us: int
    last_step: int | None
    detail: str | None

    @classmethod
    def _from_native(cls, raw: _ffi.ReactorRobotHold) -> Hold:
        last_step = int(raw.last_step)
        return cls(
            reason=_text(raw.reason) or "",
            since_us=int(raw.since_us),
            last_step=None if last_step < 0 else last_step,
            detail=_text(raw.detail),
        )


@dataclass(frozen=True)
class ConnectionEvent:
    """A step of the robot's connection.

    Attributes:
        state: ``"connected"``, ``"disconnected"`` (the session stopped being
            ready; the robot holds, and reconnects unless told not to),
            ``"reconnecting"`` (an attempt is about to start), ``"reconnected"``
            (joined, its fields set and its cameras published again) or
            ``"failed"`` (the robot gave up, and is disconnected).
        attempt: The reconnect attempt, from 1 since the connection was lost;
            0 for ``"connected"`` and ``"disconnected"``.
        session_id: The session the robot is connected to, or lost; None when
            it has none.
        detail: For a person to read: why the connection was lost, the wait
            before the attempt, or why the robot gave up; None when nothing.
    """

    state: str
    attempt: int
    session_id: str | None
    detail: str | None

    @classmethod
    def _from_native(cls, raw: _ffi.ReactorRobotConnectionEvent) -> ConnectionEvent:
        return cls(
            state=_text(raw.state) or "",
            attempt=int(raw.attempt),
            session_id=_text(raw.session_id),
            detail=_text(raw.detail),
        )


class _Stream:
    """Delivers one stream of callbacks, holds or connection steps, in the
    order they came, one call at a time.

    Without an event loop, `route` calls the callback right away, on the
    library's thread, which hands on one value at a time. With one, the value
    is queued for the one task that runs this stream's callbacks there, so an
    `async def` callback finishes before the next value's callback starts. An
    exception a callback raises is logged.
    """

    def __init__(self, what: str) -> None:
        self._what = what
        # Touched only on the loop the callbacks run on.
        self._queue: collections.deque[tuple[Callable[[Any], Any], Any]] = collections.deque()
        self._drain: asyncio.Task[None] | None = None

    def route(
        self, loop: asyncio.AbstractEventLoop | None, callback: Callable[[Any], Any], value: Any
    ) -> None:
        if loop is None:
            try:
                result = callback(value)
                if asyncio.iscoroutine(result):
                    result.close()
                    _log.error("async %s callback %r needs an event loop", self._what, callback)
            except Exception:
                _log.exception("error in %s callback %r", self._what, callback)
            return
        try:
            loop.call_soon_threadsafe(self._enqueue, callback, value)
        except RuntimeError:
            _log.debug("a %s came after its event loop closed; dropping it", self._what)

    def _enqueue(self, callback: Callable[[Any], Any], value: Any) -> None:
        self._queue.append((callback, value))
        if self._drain is None or self._drain.done():
            self._drain = asyncio.get_running_loop().create_task(self._drain_on_loop())

    async def _drain_on_loop(self) -> None:
        while self._queue:
            callback, value = self._queue.popleft()
            try:
                result = callback(value)
                if asyncio.iscoroutine(result):
                    await result
            except Exception:
                _log.exception("error in %s callback %r", self._what, callback)


def _running_loop() -> asyncio.AbstractEventLoop | None:
    try:
        return asyncio.get_running_loop()
    except RuntimeError:
        return None


def _check_reconnect(reconnect: Any) -> bool | dict[str, int | None]:
    if isinstance(reconnect, bool):
        return reconnect
    if not isinstance(reconnect, Mapping):
        raise TypeError(f"reconnect must be a bool or a mapping, not {reconnect!r}")
    known = {"initial_ms", "max_ms", "max_attempts"}
    unknown = set(reconnect) - known
    if unknown:
        raise ValueError(f"reconnect: unknown keys {sorted(unknown)}; known are {sorted(known)}")
    for key, value in reconnect.items():
        if value is not None and (
            isinstance(value, bool) or not isinstance(value, int) or value < 0
        ):
            raise ValueError(f"reconnect: {key} must be a whole number >= 0 or None, not {value!r}")
    return dict(reconnect)


# ---------------------------------------------------------------------------
# Episodes
# ---------------------------------------------------------------------------


@dataclass(frozen=True)
class Episode:
    """An episode the model started: one attempt at a task.

    Attributes:
        id: The episode, numbered from 1 in the session; the `episode_id` of
            every `Actions` computed in it.
        task: The task it was started with, or None.
        seed: The seed it was started with, or None.
        metadata: The metadata it was started with; empty when none.
    """

    id: int
    task: str | None
    seed: int | None
    metadata: dict[str, Any]
    _robot: Robot | None = field(default=None, repr=False, compare=False)

    def run(self, max_steps: int | None = None) -> EpisodeSummary:
        """Run this episode until it ends, and return how it turned out.

        The same as ``robot.run_episode(self, max_steps)``.

        Raises:
            RuntimeError: The episode was not started by a `Robot`.
        """
        if self._robot is None:
            raise RuntimeError("run(): the episode was not started by a Robot")
        return self._robot.run_episode(self, max_steps)

    def steps(self) -> list[EpisodeStep]:
        """The steps of this episode the model still keeps, in order.

        The same as ``robot.episode_steps(self)``.

        Raises:
            RuntimeError: The episode was not started by a `Robot`.
        """
        if self._robot is None:
            raise RuntimeError("steps(): the episode was not started by a Robot")
        return self._robot.episode_steps(self)

    def record(self, path: str | Path) -> EpisodeRecording:
        """Copy the files of this episode's steps into the directory `path`.

        The same as ``robot.record_episode(self, path)``.

        Raises:
            RuntimeError: The episode was not started by a `Robot`.
        """
        if self._robot is None:
            raise RuntimeError("record(): the episode was not started by a Robot")
        return self._robot.record_episode(self, path)


@dataclass(frozen=True)
class StepFile:
    """A file a step kept with its result.

    Attributes:
        name: The file's name: ``step.json``, ``episode.json``, and with the
            model's ``save_observations``, ``inputs.mp4`` and ``state.json``.
        content_type: Its media type.
        size: Its size in bytes.
    """

    name: str
    content_type: str
    size: int


@dataclass(frozen=True)
class EpisodeStep:
    """What one step of an episode did, as the model saved it in its
    ``step.json``.

    Attributes:
        number: The step's folder in the session's step results, counted from
            1: what a recording's ``steps/`` names it by.
        step: The policy's step in the session: the ``step`` of the actions it
            computed.
        capture_time_us: The stamp of the capture it observed.
        episode_id: The episode it ran in.
        episode_step: Its number in the episode, counted from 1.
        sent: Whether its chunk reached the clients: not when its episode had
            ended by the time it was computed.
        chunk: The chunk it computed, row after row; None when
            ``generate()`` returned no actions.
        dt_ms: Milliseconds between two consecutive rows, or None.
        names: The name of each column, or None.
        extra: What else the policy returned with the chunk, or None.
        generate_ms: Milliseconds ``generate()`` took.
        observation_age_ms: How old the observation was when ``generate()``
            started.
        capture_to_action_ms: From the capture to the chunk, or None when the
            robot reported no clock offset.
        task: The task of the observation, or None.
        skew_us: Each camera of the observation, by how far its frame's stamp
            was from the capture's; None when the step's input was no
            observation.
        repeated: The cameras whose frame was repeated from an earlier capture.
        missing: The cameras with no frame in the observation.
        files: The files the step kept.
        raw: The ``step.json`` as it was read, with any field this SDK does not
            know.
    """

    number: int
    step: int
    capture_time_us: int
    episode_id: int
    episode_step: int
    sent: bool
    chunk: list[list[float]] | None
    dt_ms: float | None
    names: list[str] | None
    extra: dict[str, Any] | None
    generate_ms: float
    observation_age_ms: float
    capture_to_action_ms: float | None
    task: str | None
    skew_us: dict[str, int] | None
    repeated: list[str]
    missing: list[str]
    files: tuple[StepFile, ...]
    raw: dict[str, Any] = field(repr=False)

    @classmethod
    def _from_json(cls, raw: dict[str, Any]) -> EpisodeStep:
        files = tuple(
            StepFile(name=str(f["name"]), content_type=str(f["content_type"]), size=int(f["size"]))
            for f in raw.get("files") or ()
        )
        record = {k: v for k, v in raw.items() if k not in ("files", "number")}
        return cls(
            number=int(raw["number"]),
            step=int(record["step"]),
            capture_time_us=int(record["capture_time_us"]),
            episode_id=int(record["episode_id"]),
            episode_step=int(record["episode_step"]),
            sent=bool(record.get("sent")),
            chunk=record.get("chunk"),
            dt_ms=record.get("dt_ms"),
            names=record.get("names"),
            extra=record.get("extra"),
            generate_ms=float(record["generate_ms"]),
            observation_age_ms=float(record["observation_age_ms"]),
            capture_to_action_ms=record.get("capture_to_action_ms"),
            task=record.get("task"),
            skew_us=record.get("skew_us"),
            repeated=list(record.get("repeated") or ()),
            missing=list(record.get("missing") or ()),
            files=files,
            raw=record,
        )


@dataclass(frozen=True)
class EpisodeRecording:
    """An episode's steps, recorded to a directory by `Robot.record_episode`,
    which ``reactor-robot export`` turns into a LeRobot dataset or an MCAP
    file.

    Attributes:
        path: The directory.
        session_id: The session the episode ran in.
        episode: Its ``episode.json``: task, seed, metadata, steps,
            duration_ms, and result, reason and detail once it ended.
        cameras: The cameras of its observations, in the order the model
            declares them.
        steps: The steps recorded, by their number in the step results, which
            names their folders.
    """

    path: Path
    session_id: str
    episode: dict[str, Any]
    cameras: list[str]
    steps: list[int]


@dataclass(frozen=True)
class EpisodeSummary:
    """How an episode a robot ran turned out: one per episode of
    `Robot.run_episodes`.

    Attributes:
        episode: The episode.
        result: How it turned out, as the model announced it: ``success``,
            ``failure`` or ``aborted``.
        steps: How many steps the policy ran in it, as the model counted them.
            May exceed the ``max_steps`` it ran for by the steps already on
            their way when the robot ended it.
        duration_ms: Milliseconds from its start to its end, on the runtime's
            clock.
        reached_max_steps: Whether this run ended it on its ``max_steps``-th
            chunk, rather than the model, another client or another run of
            the same episode; of several runs of one episode, only the one
            whose ``end_episode`` ended it says so.
    """

    episode: Episode
    result: str
    steps: int
    duration_ms: float
    reached_max_steps: bool


@dataclass(frozen=True)
class EpisodeEnded:
    """An episode that ended, as the model announced it to every client.

    Attributes:
        id: The episode that ended.
        result: How it turned out: ``success``, ``failure`` or ``aborted``,
            as ``end_episode`` declared it or the model decided.
        reason: What ended it, unless it succeeded: ``end_episode``,
            ``reset``, ``robot_left``, ``session_ended``,
            ``max_episode_steps``; None on success.
        detail: The free text ``end_episode`` gave with the result, or None.
        steps: How many steps the policy ran in it, as the model counted them.
        duration_ms: Milliseconds from its start to its end, on the runtime's
            clock.
    """

    id: int
    result: str
    reason: str | None
    detail: str | None
    steps: int
    duration_ms: float


class EpisodeScope:
    """An episode that runs for the length of a ``with`` or ``async with``
    block, made by `Robot.episode`.

    Entering the block starts the episode and gives the `Episode`; leaving it
    ends the episode, as aborted when the block raised. An episode that already
    ended by then (the model's step limit, an operator, a reset) is left as it
    is. The block's exception, if any, always propagates: a failure to end the
    episode on the way out is logged instead of hiding it.
    """

    def __init__(
        self,
        robot: Robot,
        task: str | None,
        seed: int | None,
        metadata: Mapping[str, Any] | None,
    ) -> None:
        self._robot = robot
        self._task = task
        self._seed = seed
        self._metadata = metadata
        self._episode: Episode | None = None

    @property
    def episode(self) -> Episode | None:
        """The episode, once the block started it."""
        return self._episode

    def __enter__(self) -> Episode:
        if self._episode is not None:
            raise RuntimeError("episode(): the block was already entered")
        self._episode = self._robot.start_episode(
            task=self._task, seed=self._seed, metadata=self._metadata
        )
        return self._episode

    def __exit__(self, exc_type: Any, exc: Any, tb: Any) -> None:
        episode = self._episode
        if episode is None:
            return
        aborted = exc_type is not None
        try:
            self._robot.end_episode(episode, aborted=aborted)
        except Exception:
            if not aborted:
                raise
            _log.exception("could not end episode %d as aborted", episode.id)

    async def __aenter__(self) -> Episode:
        """Start the episode on a worker thread.

        Cancelled while the start is under way, the block never runs and
        Python never calls `__aexit__`, while the worker thread goes on and
        may still start the episode. So the cancellation waits for the
        worker, ends whatever episode it started as aborted, and only then
        propagates.
        """
        worker = asyncio.ensure_future(asyncio.to_thread(self.__enter__))
        try:
            return await asyncio.shield(worker)
        except asyncio.CancelledError:
            await self._abort_started(worker)
            raise

    async def _abort_started(self, worker: asyncio.Future[Episode]) -> None:
        """End, as aborted, the episode `worker` started, once it is done."""
        try:
            episode = await _finished(worker)
        except Exception:
            return  # The start failed: there is no episode to end.
        end = asyncio.ensure_future(
            asyncio.to_thread(self._robot.end_episode, episode, aborted=True)
        )
        try:
            await _finished(end)
        except Exception:
            _log.exception("could not end episode %d as aborted", episode.id)

    async def __aexit__(self, exc_type: Any, exc: Any, tb: Any) -> None:
        await asyncio.to_thread(self.__exit__, exc_type, exc, tb)


async def _finished(future: asyncio.Future[Any]) -> Any:
    """What `future` comes to, waiting for it through any cancellation of the
    caller: the work it stands for runs on a thread, which a cancellation
    cannot stop."""
    while True:
        try:
            return await asyncio.shield(future)
        except asyncio.CancelledError:
            if future.done():
                return future.result()


# ---------------------------------------------------------------------------
# Capture
# ---------------------------------------------------------------------------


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
            capture_time_us: A hardware stamp on the robot's clock (`now_us`)
                instead of the capture's.

        Raises:
            InvalidArgumentError: An empty image, a buffer whose size is not
                ``width * height * 3``, a negative stamp, or a second frame for
                the same track. The capture is then unchanged.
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
            state: A JSON-serializable mapping; it carries the capture's stamp.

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


# ---------------------------------------------------------------------------
# Robot
# ---------------------------------------------------------------------------


@dataclass(frozen=True)
class ReaderStats:
    """What one reader did during a run.

    Attributes:
        kind: ``"camera"`` or ``"state"``.
        name: The camera, or None for the state.
        read: Reads back in time with something for the capture.
        empty: Reads back in time with nothing: the reader returned None, or
            something the capture refused (logged).
        late: Reads not back within half a period after their tick.
        busy: Ticks the reader was not asked at, as it was still reading.
        failed: Reads that raised.
    """

    kind: str
    name: str | None
    read: int
    empty: int
    late: int
    busy: int
    failed: int


@dataclass(frozen=True)
class RunStats:
    """What the robot's run did, as `Robot.run_stats` reads it.

    Attributes:
        running: Whether it still runs.
        hz: The rate it ticks at.
        ticks: Ticks fired.
        missed_ticks: Ticks skipped, as the loop fell a whole period behind.
        sent: Captures sent.
        send_errors: Captures not sent, as the send failed.
        empty_ticks: Ticks with nothing to send.
        readers: Each reader, cameras first, then the state.
    """

    running: bool
    hz: float
    ticks: int
    missed_ticks: int
    sent: int
    send_errors: int
    empty_ticks: int
    readers: tuple[ReaderStats, ...]

    @classmethod
    def _from_json(cls, raw: dict[str, Any]) -> RunStats:
        return cls(
            running=bool(raw["running"]),
            hz=float(raw["hz"]),
            ticks=int(raw["ticks"]),
            missed_ticks=int(raw["missed_ticks"]),
            sent=int(raw["sent"]),
            send_errors=int(raw["send_errors"]),
            empty_ticks=int(raw["empty_ticks"]),
            readers=tuple(
                ReaderStats(
                    kind=str(r["kind"]),
                    name=r["name"],
                    read=int(r["read"]),
                    empty=int(r["empty"]),
                    late=int(r["late"]),
                    busy=int(r["busy"]),
                    failed=int(r["failed"]),
                )
                for r in raw["readers"]
            ),
        )


def _frame_reader(name: str, reader: CameraReader) -> Any:
    """The C reader of camera `name`, over `reader`.

    The frame it hands back stays alive until its next call, by which time
    the library copied it.
    """
    held: list[Any] = [None]

    def read(frame_out: Any, _user_data: Any) -> int:
        # On a thread of the library: never raise into it.
        try:
            image = reader()
            if image is None:
                held[0] = None
                return 0
            # With no width and height, an image needs a shape, so `data` is
            # a ctypes array over its pixels, or None when it has none.
            data, size, width, height = _image_bytes(image, None, None)
            address = None if data is None else ctypes.addressof(data)
            held[0] = (image, data)
            frame = frame_out.contents
            frame.format = _ffi.PIXEL_FORMAT_RGB8
            frame.width = width
            frame.height = height
            frame.data = address
            frame.len = size
            return 1
        except Exception:
            _log.exception("the reader of camera %r failed", name)
            return -1

    return _ffi.ROBOT_READ_FRAME_FN(read)


def _state_reader(reader: StateReader) -> Any:
    """The C reader of the state, over `reader`.

    The JSON it hands back stays alive until its next call, by which time the
    library parsed it.
    """
    held: list[Any] = [None]

    def read(json_out: Any, _user_data: Any) -> int:
        # On a thread of the library: never raise into it.
        try:
            state = reader()
            if state is None:
                held[0] = None
                return 0
            buffer = ctypes.create_string_buffer(json.dumps(state).encode())
            held[0] = buffer
            json_out[0] = ctypes.addressof(buffer)
            return 1
        except Exception:
            _log.exception("the reader of the state failed")
            return -1

    return _ffi.ROBOT_READ_STATE_FN(read)


@dataclass(frozen=True)
class MediaReceived:
    """The media a robot received since it connected, as its transport
    decoded it, on every output of the model.

    A robot resumes none of the model's outputs, so both counts stay at zero
    unless something resumed one on the robot's connection.

    Attributes:
        video_frames: Video frames decoded.
        audio_frames: Audio frames decoded.
    """

    video_frames: int
    audio_frames: int


class Robot:
    """A robot connected to a policy model.

    It publishes the model's camera inputs, sends `Capture`s, and receives the
    `Actions` the model answers each step with. It resumes none of the model's
    outputs, so it receives no media.

    In streamed mode, the default, each capture goes out as it is sent: its
    frames as video and its state as an ``observe`` message, and the model
    steps on the newest it has. In stepped mode (``mode="stepped"``) each
    capture is one step request: one step runs at a time, and a capture sent
    while one runs waits in a slot of one, replaced by a newer one. Either
    way the actions come back the same, to `on_actions`, `execute` and the
    capture's `PendingActions`.

    Build one with the model to connect to, then connect it, as a context
    manager or with `connect`, whose future is awaited or blocked on::

        with Robot("my-policy", api_key="...") as robot:
            ...

        async with Robot("my-policy", api_key="...") as robot:
            ...

        robot = Robot("my-policy", api_key="...").connect().result(timeout=30)
        try:
            ...
        finally:
            robot.close()

    Or have the SDK run the loop: register what to read with `camera` and
    `state`, as calls or decorators, and `run`::

        robot = Robot("my-policy", api_key="...", hz=30)

        @robot.camera("scene")
        def scene():
            return camera.read()  # (height, width, 3) uint8, or None

        @robot.state
        def state():
            return {"joints": arm.joints()}

        @robot.on_actions
        def act(actions):
            arm.play(actions.chunk)

        robot.set(task_description="pick the cube")
        robot.run()  # connects, ticks at 30 Hz until Ctrl-C, closes

    All in one call::

        Robot("my-policy", api_key="...", hz=30, cameras={"scene": camera.read},
              state=read_state, on_actions=act).run()
    """

    def __init__(
        self,
        model: str,
        api_key: str | None = None,
        *,
        jwt: str | None = None,
        api_url: str = DEFAULT_API_URL,
        local: bool = False,
        mode: Literal["streamed", "stepped"] = "streamed",
        cameras: Sequence[str] | Mapping[str, CameraReader] = (),
        hz: float | None = None,
        state: StateReader | None = None,
        on_actions: ActionsCallback | None = None,
        action_timeout_ms: int | None = 1000,
        reconnect: bool | Mapping[str, int | None] = True,
    ) -> None:
        """A robot for `model`, not connected yet; nothing goes over the
        network until `connect`.

        Args:
            model: The policy model to connect to.
            api_key: An API key to exchange for a token as the robot
                connects; `jwt` wins if both are given. Neither is needed with
                `local`.
            jwt: A token to authenticate with.
            api_url: The API's base URL. Defaults to production, or to
                `LOCAL_API_URL` with `local`.
            local: Talk to a local runtime's HTTP API, with no auth.
            mode: How captures reach the model: ``"streamed"``, the default,
                or ``"stepped"``, which needs a runtime that runs stepped
                sessions; the connect fails otherwise.
            cameras: The camera tracks to publish; empty, the default,
                publishes every video input of the model. A mapping of each
                camera to its reader publishes those cameras and reads each
                with its reader, as `camera` does.
            hz: The rate `run` and `start` tick at when given none; None, the
                default, is the rate the model states.
            state: The reader of the robot's state, as `state` registers it.
            on_actions: The actions callback, as `on_actions` sets it.
            action_timeout_ms: How long the robot waits for its next chunk
                before it holds with ``"no_actions"`` (`on_hold`); None never
                holds for that reason. 1000 by default.
            reconnect: Whether the robot reconnects once its session stops
                being ready: True, the default, 250 ms after the loss, doubling
                the wait up to 5 s, for as long as it takes; False, never; or a
                mapping of ``initial_ms``, ``max_ms`` and ``max_attempts``
                overriding some of that. See `on_connection`.

        Raises:
            ValueError: A `mode` other than ``"streamed"`` or
                ``"stepped"``, a camera with no name, a negative
                `action_timeout_ms`, or a `reconnect` mapping with an unknown
                key or a value that is not a whole number.
            TypeError: A reader or `on_actions` that is not callable, or a
                `reconnect` that is neither a bool nor a mapping.
            InvalidArgumentError: `hz` is not above zero.
        """
        self._model = model
        self._api_key = api_key
        self._jwt = jwt
        # The production default with `local` means a local runtime, as for
        # `Reactor`; any other `api_url` was a real choice and is kept.
        if local and api_url == DEFAULT_API_URL:
            api_url = LOCAL_API_URL
        self._api_url = api_url
        self._local = local
        if mode not in ("streamed", "stepped"):
            raise ValueError(f'mode must be "streamed" or "stepped", not {mode!r}')
        self._mode = mode
        self._cameras = list(cameras)
        self._hz = _check_hz(hz)
        if action_timeout_ms is not None and (
            isinstance(action_timeout_ms, bool)
            or not isinstance(action_timeout_ms, int)
            or action_timeout_ms < 0
        ):
            raise ValueError(
                f"action_timeout_ms must be a whole number >= 0 or None, not {action_timeout_ms!r}"
            )
        self._action_timeout_ms = action_timeout_ms
        self._reconnect = _check_reconnect(reconnect)
        # The callbacks of the robot's playback, holds and connection.
        self._execute: RowCallback | None = None
        self._hold_route: tuple[HoldCallback, asyncio.AbstractEventLoop | None] | None = None
        self._connection_route: (
            tuple[ConnectionCallback, asyncio.AbstractEventLoop | None] | None
        ) = None
        # Each stream runs its callbacks in order, one at a time, even async.
        self._holds = _Stream("hold")
        self._connections = _Stream("connection")
        # What the robot registered: read at each tick of a run, and sent to
        # the model as it connects. Touched under `_lock`.
        self._readers: dict[str, CameraReader] = {}
        self._state: StateReader | None = None
        self._fields: dict[str, Any] = {}
        # Connected sets, in call order, for one thread to send one at a time;
        # ended by `_STOP_SETS`.
        self._sets: queue.SimpleQueue[Any] = queue.SimpleQueue()
        self._set_worker: threading.Thread | None = None
        # The C readers handed to the library, kept until it lets them go.
        self._native_readers: list[Any] = []
        # The library the robot came from, once connected, kept so that
        # releasing it never depends on which library is loaded by then.
        self._lib: Any = None
        self._handle: int | None = None
        self._connecting: RobotFuture[Robot] | None = None
        self._lock = threading.Lock()
        self._route: tuple[ActionsCallback, asyncio.AbstractEventLoop | None] | None = None
        # Each queued action carries the generation it was queued in; close()
        # moves to the next, so nothing queued before it runs after it.
        self._generation = 0
        self._pending: queue.SimpleQueue[tuple[int, ActionsCallback, Actions]] = queue.SimpleQueue()
        # Held by the thread running dispatch(), so callbacks run one at a time.
        self._dispatch_lock = threading.Lock()
        # Touched only on the loop the callback was set with.
        self._on_loop: collections.deque[tuple[int, ActionsCallback, Actions]] = collections.deque()
        self._drain: asyncio.Task[None] | None = None
        # The captures sent whose outcome the library has not handed back
        # yet, by the key passed to it as user_data. Held weakly: a future
        # nobody keeps is not kept alive for the outcome.
        self._waiting: dict[int, weakref.ref[RobotFuture[Actions]]] = {}
        self._next_wait = 0
        self._waiting_lock = threading.Lock()
        weak = weakref.ref(self)

        def deliver(raw: Any, _user_data: Any) -> None:
            # On the library's thread: never raise into it.
            try:
                robot = weak()
                if robot is not None:
                    robot._deliver(Actions._from_native(raw.contents))
            except Exception:
                _log.exception("could not deliver actions")

        self._trampoline = _ffi.ROBOT_ON_ACTIONS_FN(deliver)

        def play(raw: Any, _user_data: Any) -> None:
            # On the library's playback thread: never raise into it.
            try:
                robot = weak()
                callback = None if robot is None else robot._execute
                if callback is not None:
                    callback(ActionRow._from_native(raw.contents))
            except Exception:
                _log.exception("error in the execute callback")

        def hold(raw: Any, _user_data: Any) -> None:
            try:
                robot = weak()
                route = None if robot is None else robot._hold_route
                if route is not None:
                    robot._holds.route(route[1], route[0], Hold._from_native(raw.contents))
            except Exception:
                _log.exception("could not deliver a hold")

        def connection(raw: Any, _user_data: Any) -> None:
            try:
                robot = weak()
                if robot is None:
                    return
                event = ConnectionEvent._from_native(raw.contents)
                if event.state in ("disconnected", "failed"):
                    # The library dropped every capture waiting; so do these.
                    robot._fail_waiting("the robot lost its session before the capture got actions")
                route = robot._connection_route
                if route is not None:
                    robot._connections.route(route[1], route[0], event)
            except Exception:
                _log.exception("could not deliver a connection event")

        self._play_trampoline = _ffi.ROBOT_EXECUTE_FN(play)
        self._hold_trampoline = _ffi.ROBOT_ON_HOLD_FN(hold)
        self._connection_trampoline = _ffi.ROBOT_ON_CONNECTION_FN(connection)
        if isinstance(cameras, Mapping):
            for name, reader in cameras.items():
                self.camera(name, reader)
        if state is not None:
            self.state(state)
        if on_actions is not None:
            self.on_actions(on_actions)

        def settle(raw: Any, user_data: Any) -> None:
            # On a thread of the library: never raise into it.
            try:
                robot = weak()
                if robot is not None:
                    robot._settle(int(user_data or 0), raw.contents)
            except Exception:
                _log.exception("could not settle a capture's actions")

        self._settle_trampoline = _ffi.ROBOT_ON_PENDING_FN(settle)

    def connect(self) -> RobotFuture[Robot]:
        """Connect to the model and publish its cameras, on a thread of its
        own; returns a future of this robot, to await or to block on with
        ``result(timeout)``.

        The connect starts a session, waits until it is ready, joins it as
        ``robot`` and publishes the cameras. An attempt that fails for a
        reason of the moment (the network, a session not ready in time, a
        server error) is tried again until the session is ready, so bound it
        with the timeout of ``result`` and `cancel` it then, or let the task
        awaiting it be cancelled. Cancelling disconnects what it started.
        While a connect runs, calling this again returns the same future.

        With ``api_key``, the key is exchanged for a token once, before the
        native connect starts. Only what follows a successful exchange is
        tried again: a failed exchange, a network or server error included,
        ends the future at once with `reactor_sdk.AuthError`.

        Once joined, the cameras registered with `camera` are checked against
        the model, the fields given to `set` are set, and then the cameras
        are published.

        The future fails with:
            InvalidArgumentError: The configuration was refused.
            UnknownCameraError: A camera to publish, or one with a reader, is
                not a video input of the model, or one with a reader is not
                published; the message names it and the cameras it could be.
            RobotError: The session, the transport, a publish, the join or a
                field to set failed for good.
            reactor_sdk.AuthError: Exchanging `api_key` for a token failed;
                it is not tried again.

        Raises:
            RuntimeError: The robot is already connected, or the loaded
                libreactor_ffi has no robot functions.
        """
        lib = _lib()
        with self._lock:
            if self._handle is not None:
                raise RuntimeError("connect(): the robot is already connected")
            if self._connecting is not None and not self._connecting.done():
                return self._connecting
            future: RobotFuture[Robot] = RobotFuture()
            self._connecting = future
        threading.Thread(
            target=self._run_connect, args=(lib, future), name="reactor-robot-connect", daemon=True
        ).start()
        return future

    def _run_connect(self, lib: Any, future: RobotFuture[Robot]) -> None:
        """The connect, on its own thread, until it ends one way or another."""
        try:
            jwt = self._jwt
            if jwt is None and self._api_key is not None and not self._local:
                jwt = fetch_jwt(self._api_key, self._api_url, models=[self._model])
            with self._lock:
                readers = list(self._readers)
                fields = dict(self._fields)
            config = {
                "api_url": self._api_url,
                "model": self._model,
                "jwt": jwt,
                "local": self._local,
                "cameras": self._cameras,
                "mode": self._mode,
                "readers": readers,
                "set": fields,
                "action_timeout_ms": self._action_timeout_ms,
                "reconnect": self._reconnect,
            }
            pending = ctypes.c_void_p()
            error = ctypes.c_void_p()
            status = lib.reactor_robot_connect(
                json.dumps(config).encode(), ctypes.byref(pending), ctypes.byref(error)
            )
            _check(lib, status, error)
            connecting = ctypes.c_void_p(pending.value)
            handle = ctypes.c_void_p()
            try:
                future._on_cancel(lambda: lib.reactor_robot_connect_cancel(connecting))
                error = ctypes.c_void_p()
                status = lib.reactor_robot_connect_wait(
                    connecting, ctypes.c_int64(-1), ctypes.byref(handle), ctypes.byref(error)
                )
            finally:
                future._on_cancel(None)
                lib.reactor_robot_connect_free(connecting)
            if status == _ffi.ROBOT_CANCELLED:
                _check(lib, _ffi.ROBOT_OK, error)
                raise concurrent.futures.CancelledError()
            _check(lib, status, error)
            if not handle.value:
                raise RobotError(_ffi.ROBOT_CORE_ERROR, "connect returned no robot")
            attached, late = self._attach(lib, handle.value, future, fields)
            if not attached:
                raise concurrent.futures.CancelledError()
            if late is not None:
                try:
                    late.result()
                except Exception:
                    self.close()
                    raise
            if not future._resolve(self):
                # Cancelled just as it attached: this connect's robot only.
                self._detach(handle.value)
        except Exception as error:
            future._fail(error)

    def _attach(
        self, lib: Any, handle: int, future: RobotFuture[Robot], sent: dict[str, Any]
    ) -> tuple[bool, RobotFuture[None] | None]:
        """Take the connected robot `handle` of `lib` for the connect `future`,
        route its actions, and hand it the readers registered; False, with the
        handle released, when that connect is no longer this robot's, because
        it was cancelled or closed and maybe followed by another.

        The fields given to `set` while it connected, after its connect read
        them as `sent`, are queued in the same critical section the handle is
        taken in, so every `set` after it goes after them; their future comes
        back with True, None when there are none."""
        status = lib.reactor_robot_on_actions(ctypes.c_void_p(handle), self._trampoline, None)
        for what, set_callback, trampoline in (
            ("hold", lib.reactor_robot_on_hold, self._hold_trampoline),
            ("connection", lib.reactor_robot_on_connection, self._connection_trampoline),
        ):
            if status == _ffi.ROBOT_OK:
                status = set_callback(ctypes.c_void_p(handle), trampoline, None)
                if status != _ffi.ROBOT_OK:
                    _log.error("could not set the %s callback", what)
        if status != _ffi.ROBOT_OK:
            lib.reactor_robot_destroy(ctypes.c_void_p(handle))
            raise RobotError(status, "could not set the robot's callbacks")
        late: RobotFuture[None] | None = None
        with self._lock:
            current = self._connecting is future and not future.cancelled()
            if current:
                try:
                    if self._execute is not None:
                        self._give_execute(lib, handle)
                    for name, reader in self._readers.items():
                        self._give_camera(lib, handle, name, reader)
                    if self._state is not None:
                        self._give_state(lib, handle, self._state)
                except Exception:
                    self._release(lib, handle)
                    raise
                self._lib = lib
                self._handle = handle
                late_fields = {
                    k: v for k, v in self._fields.items() if k not in sent or sent[k] != v
                }
                if late_fields:
                    late = RobotFuture()
                    self._queue_set(json.dumps(late_fields).encode(), late)
        if not current:
            lib.reactor_robot_destroy(ctypes.c_void_p(handle))
        return current, late

    def _detach(self, handle: int) -> None:
        """Release `handle` if it is still the robot's, leaving any other alone."""
        with self._lock:
            if self._handle != handle:
                return
            self._handle = None
            worker = self._take_set_worker()
        self._release(self._lib, handle)
        self._end_set_worker(worker)

    def _give_execute(self, lib: Any, handle: int) -> None:
        """Have the library play the actions through `_execute`; under `_lock`."""
        status = lib.reactor_robot_execute(ctypes.c_void_p(handle), self._play_trampoline, None)
        if status != _ffi.ROBOT_OK:
            raise RobotError(status, "could not set the execute callback")

    def _give_camera(self, lib: Any, handle: int, name: str, reader: CameraReader) -> None:
        """Hand the library the reader of camera `name`; under `_lock`."""
        trampoline = _frame_reader(name, reader)
        error = ctypes.c_void_p()
        status = lib.reactor_robot_camera(
            ctypes.c_void_p(handle), name.encode(), trampoline, None, ctypes.byref(error)
        )
        _check(lib, status, error)
        self._native_readers.append(trampoline)

    def _give_state(self, lib: Any, handle: int, reader: StateReader) -> None:
        """Hand the library the reader of the state; under `_lock`."""
        trampoline = _state_reader(reader)
        error = ctypes.c_void_p()
        status = lib.reactor_robot_state(
            ctypes.c_void_p(handle), trampoline, None, ctypes.byref(error)
        )
        _check(lib, status, error)
        self._native_readers.append(trampoline)

    def _release(self, lib: Any, handle: int) -> None:
        """Destroy `handle`, and let go of the callbacks the library held once
        it says none can run; keep them alive for good otherwise."""
        readers, self._native_readers = self._native_readers, []
        if lib.reactor_robot_destroy(ctypes.c_void_p(handle)) != 0:
            # The library may still call them: keep them alive for good.
            _WEDGED.extend((self._trampoline, self._settle_trampoline))
            _WEDGED.extend(
                (self._play_trampoline, self._hold_trampoline, self._connection_trampoline)
            )
            _WEDGED.extend(readers)
            _log.warning("robot closed while a callback of the library was still running")

    def __enter__(self) -> Robot:
        """Connect, blocking until the robot is connected or the connect
        failed for good; see `connect`."""
        return self.connect().result()

    def __exit__(self, exc_type: Any, exc: Any, tb: Any) -> None:
        self.close()

    async def __aenter__(self) -> Robot:
        """Connect without blocking the loop; see `connect`."""
        return await self.connect()

    async def __aexit__(self, exc_type: Any, exc: Any, tb: Any) -> None:
        await asyncio.to_thread(self.close)

    def _require_handle(self, what: str) -> int:
        if self._handle is None:
            raise RuntimeError(f"{what}: the robot is closed or not connected")
        return self._handle

    @property
    def session_id(self) -> str | None:
        """The id of the session the robot is connected to, for an `Operator`
        to join; None once the robot is closed or its session has ended.

        Raises:
            RobotError: The library predates this accessor.
        """
        lib = self._lib
        with self._lock:
            if self._handle is None:
                return None
            self._require_accessors("session_id")
            ptr = lib.reactor_robot_session_id(ctypes.c_void_p(self._handle))
        if not ptr:
            return None
        try:
            return ctypes.string_at(ptr).decode("utf-8")
        finally:
            lib.reactor_free_string(ctypes.c_void_p(ptr))

    @property
    def media_received(self) -> MediaReceived:
        """The media the robot received since it connected.

        Raises:
            RuntimeError: The robot is closed.
            RobotError: The library predates this accessor.
        """
        self._require_accessors("media_received")
        video = ctypes.c_uint64()
        audio = ctypes.c_uint64()
        with self._lock:
            handle = self._require_handle("media_received")
            status = self._lib.reactor_robot_media_received(
                ctypes.c_void_p(handle), ctypes.byref(video), ctypes.byref(audio)
            )
        if status != _ffi.ROBOT_OK:
            raise RobotError(status, "could not read the media received")
        return MediaReceived(video_frames=video.value, audio_frames=audio.value)

    def _require_accessors(self, name: str) -> None:
        if not _ffi.has_robot_accessors(self._lib):
            raise RobotError(
                _ffi.ROBOT_INVALID_ARGUMENT,
                f"{name} needs a newer libreactor_ffi than the one loaded",
            )

    def _require_episodes(self, name: str) -> None:
        if not _ffi.has_robot_episodes(self._lib):
            raise RobotError(
                _ffi.ROBOT_INVALID_ARGUMENT,
                f"{name} needs a newer libreactor_ffi than the one loaded",
            )

    def capture(self) -> Capture:
        """Start a capture stamped now on the robot's clock.

        Raises:
            RuntimeError: The robot is closed.
        """
        with self._lock:
            handle = self._require_handle("capture()")
            ptr = self._lib.reactor_robot_capture_begin(ctypes.c_void_p(handle))
        if not ptr:
            raise RobotError(_ffi.ROBOT_INVALID_ARGUMENT, "could not begin a capture")
        return Capture(self, ptr)

    def send(self, capture: Capture) -> RobotFuture[Actions]:
        """Send `capture` to the model without waiting; it is consumed whether
        or not the send succeeds.

        Each frame is queued for its camera's encoder (two per camera; a full
        queue drops its oldest frame) and the state goes as an observation, all
        under the capture's stamp. Never blocks on an encoder.

        Returns a future of the capture's actions, the first whose
        ``capture_time_us`` is its stamp, to await or to block on with
        ``result(timeout)``; they reach `on_actions` all the same, and a robot
        that takes them from there may drop the future: nothing keeps it
        alive, and its outcome is let go when it comes.
        The future fails with `CaptureSkippedError` once a newer capture is
        answered first, as a model stepping on the newest observation does,
        with `CaptureFailedError` when the policy failed on its step, with
        `CaptureOtherEpisodeError` when its chunk belonged to an episode other
        than the one running, and with `NotConnectedError` when the robot
        disconnects or closes first: the outcomes of the native
        `PendingActions`, handed over by the library.

        Raises:
            NotConnectedError: The session is no longer ready; nothing was sent.
            UnknownCameraError: A frame of a camera the robot did not publish;
                nothing was sent.
            RobotError: The state was refused; the frames were queued.
            RuntimeError: The robot is closed, or the capture was already sent
                or released.
        """
        if capture._robot is not self:
            raise ValueError("send(): the capture belongs to another robot")
        lib = self._lib
        error = ctypes.c_void_p()
        future: RobotFuture[Actions] = RobotFuture()
        with self._lock:
            handle = self._require_handle("send()")
            ptr = capture._take()
            # Noted before anything leaves, so no outcome can come first.
            with self._waiting_lock:
                self._next_wait += 1
                key = self._next_wait
                self._waiting[key] = weakref.ref(future)
            status = lib.reactor_robot_send_pending(
                ctypes.c_void_p(handle),
                ctypes.c_void_p(ptr),
                self._settle_trampoline,
                ctypes.c_void_p(key),
                ctypes.byref(error),
            )
        if status != _ffi.ROBOT_OK:
            with self._waiting_lock:
                self._waiting.pop(key, None)
        _check(lib, status, error)
        return future

    def send_observation(
        self,
        frames: Mapping[str, Any] | None = None,
        state: Mapping[str, Any] | None = None,
    ) -> RobotFuture[Actions]:
        """Send one observation: `frames`, by camera, and `state`, as one
        capture stamped now on the robot's clock.

        A shortcut over `capture`, `Capture.frame`, `Capture.state` and
        `send`, with nothing of its own: it sends what they would, never
        waits, and returns the future `send` does::

            actions = robot.send_observation({"scene": image}, {"q": q}).result(timeout=1)

        Args:
            frames: RGB8 images of shape ``(height, width, 3)``, by camera
                track; each is copied once before this returns. A frame with
                a hardware stamp, or without a shape, needs `capture`.
            state: The robot's state, a JSON-serializable mapping.

        Raises:
            The errors of `Capture.frame` and `Capture.state`, with nothing
            sent, and those of `send`.
        """
        with self.capture() as cap:
            for camera, image in (frames or {}).items():
                cap.frame(camera, image)
            if state is not None:
                cap.state(state)
        return self.send(cap)

    def _settle(self, key: int, raw: Any) -> None:
        """Finish the future of the capture sent under `key` with `raw`, the
        outcome the library handed back for it."""
        with self._waiting_lock:
            ref = self._waiting.pop(key, None)
        future = ref() if ref is not None else None
        if future is None:
            return
        stamp = int(raw.capture_time_us)
        message = (raw.message or b"").decode("utf-8", "replace")
        outcome = raw.outcome
        if outcome == _ffi.PENDING_ACTIONS and raw.actions:
            future._resolve(Actions._from_native(raw.actions.contents))
        elif outcome == _ffi.PENDING_SKIPPED:
            future._fail(CaptureSkippedError(stamp, int(raw.answered_capture_time_us)))
        elif outcome == _ffi.PENDING_FAILED:
            future._fail(CaptureFailedError(int(raw.step), stamp, message))
        elif outcome == _ffi.PENDING_OTHER_EPISODE:
            future._fail(CaptureOtherEpisodeError(stamp, int(raw.episode_id) or None))
        else:
            future._fail(NotConnectedError(_ffi.ROBOT_NOT_CONNECTED, message))

    def episode(
        self,
        task: str | None = None,
        seed: int | None = None,
        metadata: Mapping[str, Any] | None = None,
    ) -> EpisodeScope:
        """An episode for the length of a ``with`` or ``async with`` block::

            with robot.episode(task="pick the cube", seed=7) as ep:
                ...  # capture, send, play the actions of ep.id

            async with robot.episode(task="pick the cube") as ep:
                ...

        Entering starts it, as `start_episode` does; leaving ends it, as
        `end_episode` does, with ``aborted=True`` when the block raised. The
        async form runs both calls on a worker thread, so the loop keeps
        running while they wait for the model.

        Args:
            task: The task the policy is asked to perform, the task of every
                observation in the episode.
            seed: An integer seed the model keeps with the episode.
            metadata: A JSON-serializable mapping kept with the episode.
        """
        return EpisodeScope(self, task, seed, metadata)

    def start_episode(
        self,
        task: str | None = None,
        seed: int | None = None,
        metadata: Mapping[str, Any] | None = None,
    ) -> Episode:
        """Start an episode, and return it once the model announced it.

        Blocks for a round trip to the model; from async code, use
        ``async with robot.episode(...)`` or `asyncio.to_thread`. Until the
        episode ends, the actions callback gets only chunks computed in it:
        one of an earlier episode still on its way is dropped.

        Args:
            task: The task the policy is asked to perform; left out when None.
            seed: An integer seed; left out when None.
            metadata: A JSON-serializable mapping; left out when None.

        Raises:
            InvalidArgumentError: A field of the wrong type.
            NotConnectedError: The robot has not joined its session.
            RobotError: The model refused: an episode already runs, or a field
                it cannot take; or the robot's role may not start episodes.
            TypeError: `metadata` is not JSON-serializable.
            RuntimeError: The robot is closed.
            RobotError: The library predates episodes.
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
            handle = self._require_handle("start_episode()")
            status = lib.reactor_robot_start_episode(
                ctypes.c_void_p(handle), start, ctypes.byref(episode_id), ctypes.byref(error)
            )
        _check(lib, status, error)
        return Episode(
            id=int(episode_id.value),
            task=task,
            seed=seed,
            metadata=dict(metadata) if metadata is not None else {},
            _robot=self,
        )

    def run_episode(self, episode: Episode, max_steps: int | None = None) -> EpisodeSummary:
        """Run `episode` until it ends, and return how it turned out.

        It ends by the model (its step limit, a reset), by another client (an
        operator declaring success or failure), or by the robot: once the
        robot handed on `max_steps` chunks of it, it ends it with
        `end_episode`, which the model reports as aborted. With `max_steps`
        None, only the model or another client ends it. An episode that
        already ended, if it is the newest that did, returns at once.

        Blocks until then, without holding the robot: captures sent from
        another thread, or from the actions callback on an event loop, are
        what make the policy step meanwhile. A callback run with `dispatch`
        needs another thread to call it. From async code, run it with
        `asyncio.to_thread`. `close()` from another thread ends the wait with
        `NotConnectedError`.

        Args:
            episode: The episode, as `start_episode` returned it.
            max_steps: The most chunks of it to hand on before ending it; 0 or
                more, or None for no limit of the robot's own.

        Raises:
            InvalidArgumentError: `episode` neither runs nor is the newest that
                ended, or `max_steps` is negative.
            NotConnectedError: The robot is not connected, or lost its session
                before the episode ended.
            RobotError: Ending it at `max_steps` failed, or the library
                predates episode runs.
            RuntimeError: The robot is closed.
        """
        if not _ffi.has_robot_episode_runs(self._lib):
            raise RobotError(
                _ffi.ROBOT_INVALID_ARGUMENT,
                "run_episode() needs a newer libreactor_ffi than the one loaded",
            )
        if max_steps is not None and max_steps < 0:
            raise InvalidArgumentError(
                _ffi.ROBOT_INVALID_ARGUMENT, f"max_steps must be 0 or more, got {max_steps}"
            )
        lib = self._lib
        with self._lock:
            handle = self._require_handle("run_episode()")
            run = lib.reactor_robot_episode_run(
                ctypes.c_void_p(handle),
                ctypes.c_uint64(episode.id),
                ctypes.c_int64(-1 if max_steps is None else max_steps),
            )
        if not run:
            raise RobotError(_ffi.ROBOT_CORE_ERROR, "could not run the episode")
        result = ctypes.c_void_p()
        error = ctypes.c_void_p()
        try:
            status = lib.reactor_episode_run_wait(
                ctypes.c_void_p(run), ctypes.byref(result), ctypes.byref(error)
            )
        finally:
            lib.reactor_episode_run_free(ctypes.c_void_p(run))
        _check(lib, status, error)
        try:
            raw = json.loads(ctypes.string_at(result.value).decode())
        finally:
            lib.reactor_free_string(result)
        return EpisodeSummary(
            episode=episode,
            result=str(raw["result"]),
            steps=int(raw["steps"]),
            duration_ms=float(raw["duration_ms"]),
            reached_max_steps=bool(raw["reached_max_steps"]),
        )

    def episode_steps(self, episode: Episode | int) -> list[EpisodeStep]:
        """The steps of `episode` the model still keeps, in order, read from
        its step results.

        The model must save step results. It keeps each step for 300 s from
        when it was saved, so read an episode while it runs or shortly after,
        and before `close()`; `record_episode` keeps them for longer. A step
        whose ``generate()`` raised keeps nothing and is left out. Blocks on
        HTTP requests, and the robot's other calls meanwhile; from async code,
        run it with `asyncio.to_thread`.

        Raises:
            NotConnectedError: The robot never connected.
            RobotError: The session has no step results (the model keeps
                none, or they aged out), or a request failed.
            RuntimeError: The robot is closed.
        """
        episode_id = episode.id if isinstance(episode, Episode) else int(episode)
        lib = self._lib
        steps = ctypes.c_void_p()
        error = ctypes.c_void_p()
        # Held across the call, as close() frees the handle under it.
        with self._lock:
            handle = self._require_handle("episode_steps()")
            status = lib.reactor_robot_episode_steps(
                ctypes.c_void_p(handle),
                ctypes.c_uint64(episode_id),
                ctypes.byref(steps),
                ctypes.byref(error),
            )
        _check(lib, status, error)
        try:
            raw = json.loads(ctypes.string_at(steps.value).decode())
        finally:
            lib.reactor_free_string(steps)
        return [EpisodeStep._from_json(step) for step in raw]

    def record_episode(self, episode: Episode | int, path: str | Path) -> EpisodeRecording:
        """Copy every file the steps of `episode` kept into the directory
        `path`, which must not exist or be empty.

        The directory holds ``recording.json``, ``episode.json`` (with how the
        episode ended, when the robot heard it end) and one folder per step
        under ``steps/``, and outlives the model's step results, which it
        keeps 300 s. ``reactor-robot export`` turns it into a LeRobot dataset
        or an MCAP file. Blocks on HTTP requests, and the robot's other calls
        meanwhile; from async code, run it with `asyncio.to_thread`.

        Raises:
            InvalidArgumentError: `path` holds anything; nothing is written.
            NotConnectedError: The robot never connected.
            RobotError: The episode has no step left, a request failed, or
                writing failed; `path` may then hold part of the recording.
            RuntimeError: The robot is closed.
        """
        episode_id = episode.id if isinstance(episode, Episode) else int(episode)
        lib = self._lib
        recording = ctypes.c_void_p()
        error = ctypes.c_void_p()
        # Held across the call, as close() frees the handle under it.
        with self._lock:
            handle = self._require_handle("record_episode()")
            status = lib.reactor_robot_episode_record(
                ctypes.c_void_p(handle),
                ctypes.c_uint64(episode_id),
                str(path).encode(),
                ctypes.byref(recording),
                ctypes.byref(error),
            )
        _check(lib, status, error)
        try:
            raw = json.loads(ctypes.string_at(recording.value).decode())
        finally:
            lib.reactor_free_string(recording)
        return EpisodeRecording(
            path=Path(raw["path"]),
            session_id=str(raw["session_id"]),
            episode=dict(raw["episode"]),
            cameras=[str(c) for c in raw["cameras"]],
            steps=[int(n) for n in raw["steps"]],
        )

    def run_episodes(
        self,
        task: str | None,
        count: int,
        before_each: Callable[[int], object] | None = None,
        max_steps: int | None = None,
    ) -> list[EpisodeSummary]:
        """Run `count` episodes of `task` in a row, and return how each turned
        out, in order: for an evaluation::

            results = robot.run_episodes("pick the cube", 10, reset_scene, max_steps=200)
            print(sum(r.result == "success" for r in results), "of", len(results))

        Before each, `before_each` is called with its index, from 0, to set
        the scene; the episode starts once it returns. Each then runs as
        `run_episode` runs it, for at most `max_steps` steps.

        Raises:
            ValueError: `count` is negative.
            Exception: The first error of `before_each`, `start_episode` or
                `run_episode`; the episodes after it are not run, and one
                `before_each` interrupted is never started.
        """
        if count < 0:
            raise ValueError(f"run_episodes(): count must be 0 or more, got {count}")
        results: list[EpisodeSummary] = []
        for index in range(count):
            if before_each is not None:
                before_each(index)
            episode = self.start_episode(task=task)
            results.append(self.run_episode(episode, max_steps))
        return results

    def end_episode(self, episode: Episode | int, *, aborted: bool = False) -> bool:
        """End `episode`, as aborted when the attempt was given up, if it
        still runs.

        Blocks for a round trip to the model. Once it returns, the actions
        callback gets no chunk of the episode.

        Args:
            episode: The episode, or its id.
            aborted: End it as ``aborted`` rather than as ``end_episode``.

        Returns:
            True when this call ended it; False when it no longer ran (the
            model's step limit, another client or a reset ended it), and
            nothing was sent, so an episode started since is never ended in
            its place.

        Raises:
            NotConnectedError: The robot has not joined its session.
            RobotError: The model refused, or the robot's role may not end
                episodes; or the library predates episodes.
            RuntimeError: The robot is closed.
        """
        self._require_episodes("end_episode()")
        episode_id = episode.id if isinstance(episode, Episode) else int(episode)
        lib = self._lib
        ended = ctypes.c_int()
        error = ctypes.c_void_p()
        with self._lock:
            handle = self._require_handle("end_episode()")
            status = lib.reactor_robot_end_episode(
                ctypes.c_void_p(handle),
                ctypes.c_uint64(episode_id),
                ctypes.c_int(1 if aborted else 0),
                ctypes.byref(ended),
                ctypes.byref(error),
            )
        _check(lib, status, error)
        return bool(ended.value)

    def on_actions(
        self,
        callback: Any = _UNSET,
        *,
        loop: asyncio.AbstractEventLoop | None = None,
    ) -> Any:
        """Set the callback that receives the actions, replacing the one before;
        None stops delivery. Actions arriving while none is set are dropped.

        Called with the callback, it sets it and returns it, so it also works
        as a decorator, ``@robot.on_actions``; called without, as
        ``@robot.on_actions(loop=loop)``, it returns the decorator.

        The callback never runs on the library's thread. Set with an event
        loop running, or with `loop`, it runs on that loop, and may be an
        `async def`. Otherwise it runs on whichever thread calls `dispatch`,
        as `run` does. Either way it gets the actions once each, in the order
        they arrived, one call at a time. An exception it raises is logged.

        Raises:
            TypeError: `callback` is neither callable nor None.
        """
        if callback is _UNSET:
            return lambda fn: self.on_actions(fn, loop=loop)
        if callback is None:
            self._route = None
            return None
        if not callable(callback):
            raise TypeError(f"on_actions(): the callback must be callable, not {callback!r}")
        if loop is None:
            try:
                loop = asyncio.get_running_loop()
            except RuntimeError:
                loop = None
        self._route = (callback, loop)
        return callback

    def execute(self, callback: RowCallback | None = None) -> Any:
        """Play the policy's actions with `callback`, one row at a time, each
        when it is due on the robot's clock, replacing the callback before.

        Called with the callback, it sets it and returns it, so it also works
        as a decorator, ``@robot.execute``; called without, as
        ``@robot.execute()``, it returns the decorator.

        Row ``i`` of a chunk is due at the chunk's ``capture_time_us`` plus
        ``i * dt_ms``. A row whose time passed before it could play is
        skipped; a chunk of a later step replaces the rows not yet played of
        the one before; a chunk of an older step is ignored. The callback
        gets an `ActionRow` on a thread of the library of its own, never the
        caller's nor the one `on_actions` uses, one row at a time, in order:
        it should hand the row to the robot and return, as one that takes
        longer than ``dt_ms`` makes the rows after it late. An exception it
        raises is logged, and that row counts as not played. It plays the same
        chunks `on_actions` gets, each before that callback.

        Once every row of a chunk was reached, the robot reports to the model
        how many played, with ``executed {step, rows}``, when its role may
        send it, so a model that waits for the robot (``trigger =
        "executed"``) steps again then. The rows still queued are dropped when
        the connection is lost.

        Raises:
            TypeError: `callback` is not callable.
            RobotError: The library refused the callback.
        """
        if callback is None:

            def register(fn: R) -> R:
                self.execute(fn)
                return fn

            return register
        if not callable(callback):
            raise TypeError(f"execute(): the callback must be callable, not {callback!r}")
        with self._lock:
            first = self._execute is None
            self._execute = callback
            if first and self._handle is not None:
                self._give_execute(self._lib, self._handle)
        return callback

    def on_hold(
        self,
        callback: Any = _UNSET,
        *,
        loop: asyncio.AbstractEventLoop | None = None,
    ) -> Any:
        """Set the callback that hears of each time the robot holds, replacing
        the one before; None stops delivery.

        A hold starts when the robot is left without fresh actions; the
        callback gets a `Hold` with its reason, once per hold, and nothing
        else that happens while the robot holds calls it again. The hold ends
        at the next chunk the robot gets, and the next reason after that
        starts a new one. It is where the robot comes to rest.

        Called with the callback, it sets it and returns it, so it also works
        as a decorator; called without, as ``@robot.on_hold(loop=loop)``, it
        returns the decorator. Set with an event loop running, or with
        `loop`, the callback runs on that loop and may be an `async def`, which
        finishes before the next call starts; otherwise it runs on a thread of
        the library of its own, one call at a time. An exception it raises is
        logged.

        Raises:
            TypeError: `callback` is neither callable nor None.
        """
        if callback is _UNSET:
            return lambda fn: self.on_hold(fn, loop=loop)
        if callback is None:
            self._hold_route = None
            return None
        if not callable(callback):
            raise TypeError(f"on_hold(): the callback must be callable, not {callback!r}")
        self._hold_route = (callback, loop if loop is not None else _running_loop())
        return callback

    def on_connection(
        self,
        callback: Any = _UNSET,
        *,
        loop: asyncio.AbstractEventLoop | None = None,
    ) -> Any:
        """Set the callback that hears of each step of the robot's connection,
        replacing the one before; None stops delivery.

        A robot whose session stops being ready while it is connected holds
        with ``"disconnected"`` (`on_hold`) and, unless built with
        ``reconnect=False``, reconnects: it resumes the same session, or
        starts a new one when the runtime no longer keeps it, then joins, sets
        the fields given to `set` and publishes its cameras again. The frames
        it had queued are dropped, so the first frame each camera sends on the
        new connection is a keyframe of a fresh capture. A run started with
        `run` or `start` goes on throughout. The callback gets a
        `ConnectionEvent` for each step: ``"disconnected"``,
        ``"reconnecting"`` before each attempt, then ``"reconnected"``, or
        ``"failed"`` once the robot gave up, and is disconnected. The first
        connect's ``"connected"`` is told as the robot connects, before the
        callback reaches the library, so it may not be heard.

        Called with the callback, it sets it and returns it, so it also works
        as a decorator; it runs as `on_hold`'s does.

        Raises:
            TypeError: `callback` is neither callable nor None.
        """
        if callback is _UNSET:
            return lambda fn: self.on_connection(fn, loop=loop)
        if callback is None:
            self._connection_route = None
            return None
        if not callable(callback):
            raise TypeError(f"on_connection(): the callback must be callable, not {callback!r}")
        self._connection_route = (callback, loop if loop is not None else _running_loop())
        return callback

    def camera(self, name: str, reader: CameraReader | None = None) -> Any:
        """Read camera `name` with `reader` at each tick of `run` or `start`,
        replacing the reader it had.

        Called with the reader, it registers it and returns it; called
        without, it returns a decorator that does::

            robot.camera("scene", camera.read)

            @robot.camera("wrist")
            def wrist():
                return wrist_camera.read()

        The reader takes no argument and returns the camera's newest RGB8
        frame, an array of shape ``(height, width, 3)`` of uint8, or None when
        it has none this tick. It runs on a thread of the library of its own,
        one read at a time, and must return within half a period, or its
        frame is left out of that tick. Its frame is copied as soon as it
        returns. A reader that raises is logged, and asked again at the next
        tick.

        Registered before `connect`, the camera is checked as the robot
        connects, which fails with `UnknownCameraError` for one the model does
        not declare or the robot does not publish. Registered after, it is
        checked by `start`. A run already started keeps its readers.

        Raises:
            ValueError: `name` is empty.
            TypeError: `reader` is not callable.
            RuntimeError: The robot is closed while connecting.
        """
        if not isinstance(name, str) or not name:
            raise ValueError(f"camera(): a camera needs a name, got {name!r}")
        if reader is None:

            def register(fn: R) -> R:
                self.camera(name, fn)
                return fn

            return register
        if not callable(reader):
            raise TypeError(f"camera(): the reader of {name!r} must be callable, not {reader!r}")
        with self._lock:
            self._readers[name] = reader
            if self._handle is not None:
                self._give_camera(self._lib, self._handle, name, reader)
        return reader

    def state(self, reader: StateReader | None = None) -> Any:
        """Read the robot's state with `reader` at each tick of `run` or
        `start`, replacing the reader it had.

        Called with the reader, it registers it and returns it, so it also
        works as a decorator, ``@robot.state``; called without, as
        ``@robot.state()``, it returns the decorator.

        The reader takes no argument and returns the state, a
        JSON-serializable mapping, or None when it has none this tick. It runs
        as a camera's reader does (`camera`).

        Raises:
            TypeError: `reader` is not callable.
        """
        if reader is None:

            def register(fn: R) -> R:
                self.state(fn)
                return fn

            return register
        if not callable(reader):
            raise TypeError(f"state(): the reader must be callable, not {reader!r}")
        with self._lock:
            self._state = reader
            if self._handle is not None:
                self._give_state(self._lib, self._handle, reader)
        return reader

    def set(self, **fields: Any) -> RobotFuture[None]:
        """Set fields of the model: each as its ``set_<field>`` command, with
        ``{<field>: value}``, the way a model's inputs are set::

            robot.set(task_description="pick the cube")

        The fields are kept, each replacing the value it had, and set at
        every `connect`, once the robot joined and before its cameras are
        published. While connected, those given here are also set now, on the
        robot's set thread, one call after another in the order they were
        made: the future ends once the model took them. While not, it ends at
        once, and they wait for the connect. Cancelling the future cancels the
        set: it stops waiting at once, and no field after the one on its way
        is sent; the fields stay kept. A set the robot closes under settles
        as one while not connected.

        The future fails with:
            RobotError: The robot's role may not set a field, as for one the
                model does not have, or the model refused it; the fields after
                it are not set, and all stay kept, so the next connect fails
                on it the same way.
            NotConnectedError: The robot lost its session.

        Raises:
            TypeError: A value is not JSON-serializable; nothing is kept.
        """
        encoded = json.dumps(fields).encode()
        future: RobotFuture[None] = RobotFuture()
        # Recorded and queued in one critical section, so the order of the
        # queue is the order the fields were recorded in, and the model ends
        # with the value `fields` holds.
        with self._lock:
            self._fields.update(fields)
            if self._handle is not None and fields:
                self._queue_set(encoded, future)
                return future
        future._resolve(None)
        return future

    def _queue_set(self, encoded: bytes, future: RobotFuture[None]) -> None:
        """Queue a connected set for the set thread, started if need be;
        under `_lock`. One thread sends them in the order they were queued."""
        self._sets.put((encoded, future))
        if self._set_worker is None:
            self._set_worker = threading.Thread(
                target=Robot._send_sets,
                args=(weakref.ref(self), self._sets),
                name="reactor-robot-set",
                daemon=True,
            )
            self._set_worker.start()

    def _take_set_worker(self) -> tuple[threading.Thread, queue.SimpleQueue[Any]] | None:
        """Take the set thread and its queue from the robot, for
        `_end_set_worker`; under `_lock`. A later set starts another."""
        if self._set_worker is None:
            return None
        taken = (self._set_worker, self._sets)
        self._set_worker = None
        self._sets = queue.SimpleQueue()
        return taken

    @staticmethod
    def _end_set_worker(taken: tuple[threading.Thread, queue.SimpleQueue[Any]] | None) -> None:
        """End the set thread `taken`, once the sets queued before are settled,
        and wait for it; outside `_lock`, which a set takes."""
        if taken is None:
            return
        worker, sets = taken
        sets.put(_STOP_SETS)
        if worker is not threading.current_thread():
            worker.join()

    @staticmethod
    def _send_sets(robot: weakref.ref[Robot], sets: queue.SimpleQueue[Any]) -> None:
        """The set thread: each connected set in call order, until
        `_STOP_SETS`. Holds the robot only while it sends, so a robot no
        longer used can still be freed."""
        while True:
            item = sets.get()
            if item is _STOP_SETS:
                return
            encoded, future = item
            alive = robot()
            if alive is None:
                future._resolve(None)
                continue
            alive._run_set(encoded, future)
            del alive

    def _run_set(self, encoded: bytes, future: RobotFuture[None]) -> None:
        """Send one connected set and settle its future: on a cancel, the
        native set is cancelled, and sends no field after the one on its way.
        One closed meanwhile, or before its turn, settles as a set while not
        connected does: its fields wait for the next connect."""
        if future.done():
            return  # cancelled before its turn
        try:
            lib = self._lib
            pending = ctypes.c_void_p()
            error = ctypes.c_void_p()
            with self._lock:
                handle = self._handle
                if handle is None:
                    future._resolve(None)
                    return
                status = lib.reactor_robot_set_begin(
                    ctypes.c_void_p(handle), encoded, ctypes.byref(pending), ctypes.byref(error)
                )
            _check(lib, status, error)
            native = ctypes.c_void_p(pending.value)
            try:
                future._on_cancel(lambda: lib.reactor_robot_set_cancel(native))
                while True:
                    error = ctypes.c_void_p()
                    status = lib.reactor_robot_set_wait(
                        native, ctypes.c_int64(_SET_POLL_MS), ctypes.byref(error)
                    )
                    if status != _ffi.ROBOT_PENDING:
                        break
                    _check(lib, _ffi.ROBOT_OK, error)
                    if self._handle != handle:
                        # Closed while it waits: nothing answers it any more.
                        lib.reactor_robot_set_cancel(native)
            finally:
                future._on_cancel(None)
                lib.reactor_robot_set_free(native)
            if status == _ffi.ROBOT_CANCELLED:
                _check(lib, _ffi.ROBOT_OK, error)
                # Cancelled by its caller, it is cancelled already; by a close,
                # its fields wait for the next connect.
                future._resolve(None)
                return
            _check(lib, status, error)
            future._resolve(None)
        except Exception as error:
            future._fail(error)

    @property
    def fields(self) -> dict[str, Any]:
        """The fields given to `set`, each with its newest value: what every
        connect sets."""
        with self._lock:
            return dict(self._fields)

    def start(self, hz: float | None = None) -> None:
        """Start the robot's loop on a thread of the library, and return at
        once.

        At `hz` ticks a second (default: the `hz` the robot was built with, or
        else the rate the model states), each tick stamps one capture, reads
        every camera and the state into it in parallel with their readers,
        each within half a period, and sends it as `send` does. The ticks
        never drift: a late one never pushes the next, and those the loop fell
        a whole period behind on are skipped. The actions reach `on_actions`.
        It runs until `stop` or `close`.

        Raises:
            InvalidArgumentError: `hz` is not above zero, the model states no
                rate and none was given, there is no reader, or a run already
                runs.
            UnknownCameraError: A reader of a camera the robot did not publish.
            NotConnectedError: The robot lost its session.
            RuntimeError: The robot is closed or not connected.
        """
        rate = _check_hz(hz) if hz is not None else self._hz
        lib = self._lib
        error = ctypes.c_void_p()
        with self._lock:
            handle = self._require_handle("start()")
            status = lib.reactor_robot_start(
                ctypes.c_void_p(handle), ctypes.c_double(rate or 0.0), ctypes.byref(error)
            )
        _check(lib, status, error)

    def stop(self) -> None:
        """Stop the robot's loop, if it runs, without waiting: no tick fires
        after the one in flight. Safe from any thread, and from a signal
        handler's thread; does nothing on a robot closed or not running."""
        with self._lock:
            if self._handle is not None:
                self._lib.reactor_robot_stop(ctypes.c_void_p(self._handle))

    @property
    def run_stats(self) -> RunStats | None:
        """What the robot's newest run did so far; None before it ever ran,
        and once the robot is closed."""
        lib = self._lib
        out = ctypes.c_void_p()
        error = ctypes.c_void_p()
        with self._lock:
            if self._handle is None:
                return None
            status = lib.reactor_robot_run_stats(
                ctypes.c_void_p(self._handle), ctypes.byref(out), ctypes.byref(error)
            )
        _check(lib, status, error)
        try:
            raw = json.loads(ctypes.string_at(out.value).decode())
        finally:
            lib.reactor_free_string(out)
        return None if raw is None else RunStats._from_json(raw)

    def run(self, hz: float | None = None) -> RunStats | None:
        """Run the robot's loop as `start` does, and block until it ends; return
        what it did.

        A robot not connected yet is connected first, and closed on the way
        out. Meanwhile this thread runs the actions callbacks, as `dispatch`
        does, for a callback set without an event loop. The run ends with
        `stop` from another thread, `close`, or Ctrl-C, which stops it and is
        raised again once it stopped. From async code, use `start` and `stop`.

        Returns:
            What the run did, or None when the robot was closed before it
            could tell.

        Raises:
            The errors of `connect` and `start`, and KeyboardInterrupt.
        """
        opened = self._handle is None
        # Kept, so Ctrl-C while it connects cancels it: a connect that goes on
        # could attach a session after run() is gone.
        connecting = self.connect() if opened else None
        stats: RunStats | None = None
        try:
            if connecting is not None:
                connecting.result()
            self.start(hz)
            while True:
                current = self.run_stats
                if current is None:
                    return stats
                stats = current
                if self._run_exited():
                    # Read again once the loop left its last tick: its
                    # counters are final only now.
                    return self.run_stats or stats
                self.dispatch(timeout=_RUN_POLL_S)
        except KeyboardInterrupt:
            if connecting is not None:
                connecting.cancel()
            self.stop()
            raise
        finally:
            if opened:
                self.close()

    def _run_exited(self) -> bool:
        """Whether the robot's newest run has ended: its loop left its last
        tick, not only was asked to stop. True once the robot is closed."""
        lib = self._lib
        error = ctypes.c_void_p()
        with self._lock:
            if self._handle is None:
                return True
            status = lib.reactor_robot_run_wait(
                ctypes.c_void_p(self._handle), ctypes.c_int64(0), ctypes.byref(error)
            )
        if status == _ffi.ROBOT_PENDING:
            _check(lib, _ffi.ROBOT_OK, error)
            return False
        _check(lib, status, error)
        return True

    def dispatch(self, timeout: float | None = 0.0) -> int:
        """Run the actions callbacks waiting for a thread, on this one.

        For a callback set without an event loop. Waits up to `timeout` seconds
        (None: for ever) for the first actions, then runs every one already
        waiting, and returns how many ran. Threads calling it at once take
        turns: callbacks never overlap and keep the order the actions arrived
        in. Actions queued before `close()` never run.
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

    def _deliver(self, actions: Actions) -> None:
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
        self, generation: int, callback: ActionsCallback, actions: Actions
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
        """Disconnect and release the robot, or cancel its connect. Idempotent;
        the robot may connect again after.

        Stops the run, if one runs. Blocks while an actions delivery or a read
        in flight returns, then while the session ends. Actions queued for
        `dispatch()` or an event loop and not run yet never run. Captures still
        open stay usable only to `close()`.
        """
        with self._lock:
            handle, self._handle = self._handle, None
            # A connect still running sees it is no longer this robot's, and
            # releases only what it connected itself.
            connecting, self._connecting = self._connecting, None
            # Ended below, once the sets queued before it are settled.
            worker = self._take_set_worker()
        if connecting is not None:
            connecting.cancel()
        if handle is None:
            self._end_set_worker(worker)
            return
        # Actions queued for a thread or a loop and not run yet are dropped;
        # a callback already running finishes.
        self._generation += 1
        while True:
            try:
                self._pending.get_nowait()
            except queue.Empty:
                break
        self._release(self._lib, handle)
        self._end_set_worker(worker)
        # The library hands back no outcome once destroyed: the waits still
        # open end here.
        self._fail_waiting("the robot closed before the capture got actions")

    def _fail_waiting(self, why: str) -> None:
        """Fail every capture still waiting for its actions with
        `NotConnectedError`, and forget them."""
        with self._waiting_lock:
            waiting, self._waiting = self._waiting, {}
        for ref in waiting.values():
            future = ref()
            if future is not None:
                future._fail(NotConnectedError(_ffi.ROBOT_NOT_CONNECTED, why))

    def __del__(self) -> None:
        try:
            self.close()
        except Exception:
            pass
