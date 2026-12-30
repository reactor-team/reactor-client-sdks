"""The robot: a connection to a policy model, its captures, and its actions.

Everything here is a thin layer over the robot's C ABI in libreactor_robot,
reached through `reactor_robot._ffi`. The library is loaded on first use, not
on import.
"""

from __future__ import annotations

import asyncio
import collections
import concurrent.futures
import contextlib
import ctypes
import json
import logging
import math
import queue
import threading
import weakref
from collections.abc import Callable, Coroutine, Iterator, Mapping, Sequence
from dataclasses import dataclass, field
from pathlib import Path
from typing import Any, Literal, TypeVar, cast, get_args

from . import _ffi
from ._actions import ActionRow, Actions, _Dispatcher, _EpisodeGate
from ._auth import DEFAULT_API_URL, LOCAL_API_URL, fetch_jwt
from ._capture import Capture, _image_bytes
from ._errors import (
    CaptureFailedError,
    CaptureOtherEpisodeError,
    CaptureSkippedError,
    InvalidArgumentError,
    NotConnectedError,
    RobotClosedError,
    RobotError,
    UnknownCameraError,  # noqa: F401 - re-exported from its old home
    UnknownTrackError,  # noqa: F401 - re-exported from its old home
    _check,
    _lib,
)
from ._future import RobotFuture

_log = logging.getLogger("reactor_robot")

#: The largest count a C ``uint64_t`` holds.
_UINT64_MAX = 2**64 - 1

#: What `on_actions` accepts: a plain function, or an `async def` one when the
#: actions are delivered on an event loop.
ActionsCallback = Callable[["Actions"], Coroutine[Any, Any, None] | None]
EpisodeCallback = Callable[[Any], Coroutine[Any, Any, None] | None]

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

#: The longest `Robot.halt` waits for a row when given a `timeout`, in seconds:
#: a year, so that an infinite one fits the library's integer.
_MAX_WAIT_S = 365 * 24 * 3600.0

#: Ends the set thread, queued behind the sets before it.
_STOP_SETS: Any = object()


# ---------------------------------------------------------------------------
# Errors
# ---------------------------------------------------------------------------


def _free_error(lib: Any, error: ctypes.c_void_p) -> None:
    """Release the message a call stored in `error`, if any, and clear it."""
    if error.value:
        lib.reactor_robot_free_string(error)
        error.value = None


def _episode_end(result: EpisodeResult | None, detail: str | None, aborted: bool) -> bytes | None:
    """What an episode's end declares, as the library takes it; None when
    `aborted` alone says it all."""
    if result is None and detail is None:
        return None
    if result is not None and result not in get_args(EpisodeResult):
        problem = f"result must be success, failure or aborted, got {result!r}"
    elif aborted and result not in (None, "aborted"):
        problem = f"aborted=True contradicts the result {result!r}"
    elif detail is not None and not isinstance(detail, str):
        problem = f"detail must be a string, got {detail!r}"
    else:
        fields = {"result": "aborted" if aborted else result, "detail": detail}
        return json.dumps({k: v for k, v in fields.items() if v is not None}).encode()
    raise InvalidArgumentError(_ffi.ROBOT_INVALID_ARGUMENT, f"end_episode(): {problem}")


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
# Actions
# ---------------------------------------------------------------------------


def _text(raw: bytes | None) -> str | None:
    return None if raw is None else raw.decode("utf-8", "replace")


@dataclass(frozen=True)
class Hold:
    """A time the robot is left without fresh actions, as it started.

    Attributes:
        reason: Why: ``"no_actions"`` (no chunk within `action_timeout_ms`),
            ``"actions_failed"`` (the policy failed on a step),
            ``"disconnected"`` (the session stopped being ready),
            ``"episode_ended"`` (the running episode ended),
            ``"policy_disabled"`` (an operator turned the policy off) or
            ``"halted"`` (`Robot.halt`).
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


#: How an episode turned out, as `Robot.end_episode` and
#: `Operator.end_episode` declare it.
EpisodeResult = Literal["success", "failure", "aborted"]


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

    def run(self, max_steps: int | None = None) -> RobotFuture[EpisodeSummary]:
        """Run this episode until it ends; returns a future of how it turned
        out.

        The same as ``robot.run_episode(self, max_steps)``.

        Raises:
            RuntimeError: The episode was not started by a `Robot`.
        """
        if self._robot is None:
            raise RuntimeError("run(): the episode was not started by a Robot")
        return self._robot.run_episode(self, max_steps)

    def end(
        self, result: EpisodeResult | None = None, detail: str | None = None
    ) -> RobotFuture[bool]:
        """End this episode with how it turned out, if it still runs; returns
        a future of whether this call ended it.

        The same as ``robot.end_episode(self, result, detail)``::

            with robot.episode(task="pick the cube") as ep:
                ...
                ep.end("success" if sim.solved() else "failure").result()

        Raises:
            RuntimeError: The episode was not started by a `Robot`.
        """
        if self._robot is None:
            raise RuntimeError("end(): the episode was not started by a Robot")
        return self._robot.end_episode(self, result, detail)

    def steps(self) -> RobotFuture[list[EpisodeStep]]:
        """A future of the steps of this episode the model still keeps, in
        order.

        The same as ``robot.episode_steps(self)``.

        Raises:
            RuntimeError: The episode was not started by a `Robot`.
        """
        if self._robot is None:
            raise RuntimeError("steps(): the episode was not started by a Robot")
        return self._robot.episode_steps(self)

    def record(self, path: str | Path) -> RobotFuture[EpisodeRecording]:
        """Copy the files of this episode's steps into the directory `path`;
        returns a future of the recording.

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
    ended by then (`Episode.end`, the model's step limit, an operator, a reset)
    is left as it is. Leaving declares nothing of how the episode turned out,
    which the model records as aborted: `Episode.end` in the block does.

    The block's exception, if any, always propagates: a failure to end the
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
        # An `ep.end("success")` nobody waited for: this end must not overtake it.
        self._robot._wait_for_end(episode.id)
        try:
            self._robot.end_episode(episode, aborted=aborted).result()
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
            asyncio.to_thread(lambda: self._robot.end_episode(episode, aborted=True).result())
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


def _settle_into(future: RobotFuture[T], work: Callable[[], T]) -> None:
    """Finish `future` with what `work` returns or raises."""
    try:
        value = work()
    except BaseException as error:
        future._fail(error)
    else:
        future._resolve(value)


class _EpisodesFuture(RobotFuture["list[EpisodeSummary]"]):
    """The future of `Robot.run_episodes`.

    Ctrl-C while `result` waits cancels the run, waits until the abort attempt
    finishes, and is raised again, with the episodes that finished as its
    ``finished``.
    """

    def __init__(self) -> None:
        super().__init__()
        # Set once the run's thread is done with the run.
        self._settled = threading.Event()
        self._finished: list[EpisodeSummary] = []

    def result(self, timeout: float | None = None) -> list[EpisodeSummary]:
        try:
            return super().result(timeout)
        except KeyboardInterrupt as interrupt:
            self.cancel()
            self._settled.wait()
            interrupt.finished = list(self._finished)  # type: ignore[attr-defined]
            raise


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
        role: str | None = None,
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
            role: The role to join the session as; None, the default, joins
                as ``robot``. Whatever its name, the model must let it step
                the policy (``step`` true in its ``joined``), or the connect
                fails.

        Raises:
            ValueError: A `mode` other than ``"streamed"`` or
                ``"stepped"``, a camera with no name, a negative
                `action_timeout_ms`, or a `reconnect` mapping with an unknown
                key or a value that is not a whole number, or an empty `role`.
            TypeError: A reader or `on_actions` that is not callable, a
                `reconnect` that is neither a bool nor a mapping, or a `role`
                that is not a string.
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
        if role is not None:
            if not isinstance(role, str):
                raise TypeError(f"role must be a str, not {type(role).__name__}")
            if not role:
                raise ValueError("role must not be empty")
        self._role = role
        # The callbacks of the robot's playback, holds and connection.
        self._execute: tuple[RowCallback, bool] | None = None
        self._hold_route: tuple[HoldCallback, asyncio.AbstractEventLoop | None] | None = None
        self._episode_route: tuple[EpisodeCallback, asyncio.AbstractEventLoop | None] | None = None
        self._connection_route: (
            tuple[ConnectionCallback, asyncio.AbstractEventLoop | None] | None
        ) = None
        # Whether `halt` was called since `resume`, and what it was given, for
        # a connection made meanwhile to start halted. Touched without
        # `_lock`, as `halt` may run in a signal handler.
        # The newest `end_episode` and its episode, for the block to wait on.
        self._ending: tuple[int, RobotFuture[bool]] | None = None
        self._halt_kept = False
        self._halt_detail: bytes | None = None
        # Each stream runs its callbacks in order, one at a time, even async.
        self._holds = _Stream("hold")
        self._boundaries = _Stream("episode")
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
        # The calls that hold the handle, one token each, and the handles
        # closed while a call held them, destroyed once none does
        # (`_lease`). Both are touched without `_lock`: list.append, remove
        # and pop are atomic, so taking the handle never waits, from any
        # thread or from a signal handler.
        self._users: list[object] = []
        self._retired: list[tuple[Any, int, list[Any]]] = []
        self._connecting: RobotFuture[Robot] | None = None
        # Guards the robot's state. Never held across a native call that
        # waits on the network or on a callback.
        self._lock = threading.Lock()
        self._route: tuple[ActionsCallback, asyncio.AbstractEventLoop | None] | None = None
        # The actions on their way to the callback, on its loop or for
        # dispatch(), where only the newest waits by default (`on_actions`);
        # close() drops what it still holds.
        self._calls = _Dispatcher(
            "actions callback",
            "actions arrived after the event loop closed; dropping them",
            maxsize=1,
        )
        # Which of those may still run: none of an episode that is over.
        self._episodes = _EpisodeGate()
        # The captures sent whose outcome the library has not handed back
        # yet, by the key passed to it as user_data. Held weakly: a future
        # nobody keeps is not kept alive for the outcome.
        self._waiting: dict[int, weakref.ref[RobotFuture[Actions | None]]] = {}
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

        def play(raw: Any, _user_data: Any) -> int:
            # On the library's playback thread: never raise into it. A row the
            # callback raised on, or that no callback took, did not play.
            robot = weak()
            route = None if robot is None else robot._execute
            if robot is None or route is None:
                return _ffi.ROW_FAILED
            callback, halts = route
            try:
                callback(ActionRow._from_native(raw.contents))
            except BaseException as error:
                # Halted before anything else, so no later row plays whatever
                # becomes of the rest.
                if halts:
                    robot._halt_on(error)
                _log.exception("error in the execute callback")
                return _ffi.ROW_FAILED
            return _ffi.ROW_PLAYED

        def hold(raw: Any, _user_data: Any) -> None:
            try:
                robot = weak()
                route = None if robot is None else robot._hold_route
                if robot is not None and route is not None:
                    robot._holds.route(route[1], route[0], Hold._from_native(raw.contents))
            except Exception:
                _log.exception("could not deliver a hold")

        def boundary(raw: bytes, _user_data: Any) -> None:
            # On the library's actions thread: never raise into it.
            try:
                robot = weak()
                if robot is None:
                    return
                from ._operator_episode import _boundary

                heard = _boundary(raw)
                if isinstance(heard, Episode):
                    robot._episodes.started(heard.id)
                elif heard.reason != "max_episode_steps":
                    # A model at its own step limit sends its last chunk and
                    # the end back to back: that chunk still runs, until the
                    # next episode starts.
                    robot._episodes.ended(heard.id)
                route = robot._episode_route
                if route is not None:
                    robot._boundaries.route(route[1], route[0], heard)
            except Exception:
                _log.exception("could not deliver an episode boundary")

        def connection(raw: Any, _user_data: Any) -> None:
            try:
                robot = weak()
                if robot is None:
                    return
                event = ConnectionEvent._from_native(raw.contents)
                if event.state in ("disconnected", "failed"):
                    # The library dropped every capture waiting; so do these.
                    robot._fail_waiting("the robot lost its session before the capture got actions")
                    # The robot may be back in a new session, whose episodes
                    # are numbered from 1 again.
                    robot._episodes = _EpisodeGate(before=robot._episodes)
                route = robot._connection_route
                if route is not None:
                    robot._connections.route(route[1], route[0], event)
            except Exception:
                _log.exception("could not deliver a connection event")

        self._play_trampoline = _ffi.ROBOT_EXECUTE_FN(play)
        self._hold_trampoline = _ffi.ROBOT_ON_HOLD_FN(hold)
        self._episode_trampoline = _ffi.ROBOT_ON_EPISODE_FN(boundary)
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
        its role (``robot`` by default) and publishes the cameras. An attempt that fails for a
        reason of the moment (the network, a session not ready in time, a
        server error) is tried again until the session is ready, so bound it
        with the timeout of ``result`` and `cancel` it then, or let the task
        awaiting it be cancelled. Cancelling disconnects what it started.
        While a connect runs, calling this again returns the same future.

        With ``api_key``, the key is exchanged for a token once, before the
        native connect starts. Only what follows a successful exchange is
        tried again: a failed exchange, a network or server error included,
        ends the future at once with `reactor_robot.AuthError`.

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
            reactor_robot.AuthError: Exchanging `api_key` for a token failed;
                it is not tried again.

        Raises:
            RuntimeError: The robot is already connected, or the loaded
                libreactor_robot has no robot functions.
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
            if self._role is not None:
                config["role"] = self._role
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
        if status == _ffi.ROBOT_OK and _ffi.has_robot_on_episode(lib):
            status = lib.reactor_robot_on_episode(
                ctypes.c_void_p(handle), self._episode_trampoline, None
            )
            if status != _ffi.ROBOT_OK:
                _log.error("could not set the episode callback")
        if status != _ffi.ROBOT_OK:
            lib.reactor_robot_destroy(ctypes.c_void_p(handle))
            raise RobotError(status, "could not set the robot's callbacks")
        late: RobotFuture[None] | None = None
        with self._lock:
            current = self._connecting is future and not future.cancelled()
            if current:
                try:
                    # Before the callback: no row of this connection may play
                    # while the robot is halted.
                    self._keep_halt(lib, handle)
                    if self._execute is not None:
                        self._give_execute(lib, handle)
                    for name, reader in self._readers.items():
                        self._give_camera(lib, handle, name, reader)
                    if self._state is not None:
                        self._give_state(lib, handle, self._state)
                except Exception:
                    readers, self._native_readers = self._native_readers, []
                    self._release(lib, handle, readers)
                    raise
                self._lib = lib
                self._handle = handle
                # Again: a halt() that found no handle until now.
                self._keep_halt(lib, handle)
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
            readers, self._native_readers = self._native_readers, []
            worker = self._take_set_worker()
        self._retire(self._lib, handle, readers)
        self._end_set_worker(worker)

    def _take(self) -> tuple[object, int | None]:
        """Hold the robot's handle for a call: a token to give back to
        `_give_back`, and the handle, or None when the robot is closed or not
        connected. Takes no lock.

        While a call holds it, the handle stays valid: a close meanwhile only
        retires it, and the last call to give it back destroys it.
        """
        token = object()
        self._users.append(token)
        # Read after the token is in: a close that retires this handle now
        # sees the token and leaves the handle to it.
        return token, self._handle

    def _give_back(self, token: object) -> None:
        """Give back the handle `_take` held under `token`."""
        self._users.remove(token)
        self._reap(deferred=True)

    @contextlib.contextmanager
    def _maybe_lease(self) -> Iterator[int | None]:
        """The robot's handle for the length of the block, or None when the
        robot is closed or not connected; see `_take`."""
        token, handle = self._take()
        try:
            yield handle
        finally:
            self._give_back(token)

    @contextlib.contextmanager
    def _lease(self, what: str) -> Iterator[int]:
        """The robot's handle for the length of the block; see `_take`.

        Raises:
            RobotClosedError: The robot is closed or not connected.
        """
        with self._maybe_lease() as handle:
            yield self._require_handle(what, handle)

    def _retire(self, lib: Any, handle: int, readers: list[Any]) -> None:
        """Destroy `handle`, no longer the robot's, once no call holds it: at
        once when none does."""
        self._retired.append((lib, handle, readers))
        self._reap(deferred=False)

    def _reap(self, deferred: bool) -> None:
        """Destroy each retired handle, if no call holds a handle.

        `deferred` when the last call to give a handle back is what frees it:
        it is destroyed on a thread of its own then, since that call may run
        inside a callback of the library, which destroy waits for, or in a
        signal handler.
        """
        while not self._users:
            try:
                lib, handle, readers = self._retired.pop()
            except IndexError:
                return
            if deferred:
                threading.Thread(
                    target=self._release,
                    args=(lib, handle, readers),
                    name="reactor-robot-close",
                    daemon=True,
                ).start()
            else:
                self._release(lib, handle, readers)

    def _keep_halt(self, lib: Any, handle: int) -> None:
        """Halt the playback of `handle` if the robot is halted."""
        if self._halt_kept and _ffi.has_robot_halt(lib):
            lib.reactor_robot_halt(ctypes.c_void_p(handle), self._halt_detail, 0, None)

    def _halt_on(self, error: BaseException) -> None:
        """Halt because the execute callback raised `error`; never raises."""
        try:
            try:
                detail = f"the execute callback raised {type(error).__name__}: {error}"
            except Exception:
                detail = "the execute callback raised"
            self.halt(detail)
        except Exception:
            _log.exception("could not halt the playback")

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

    def _release(self, lib: Any, handle: int, readers: list[Any]) -> None:
        """Destroy `handle`, and let go of the callbacks the library held,
        `readers` among them, once it says none can run; keep them alive for
        good otherwise. No call may hold `handle`."""
        if lib.reactor_robot_destroy(ctypes.c_void_p(handle)) != 0:
            # The library may still call them: keep them alive for good.
            _WEDGED.extend((self._trampoline, self._settle_trampoline))
            _WEDGED.extend(
                (
                    self._play_trampoline,
                    self._hold_trampoline,
                    self._connection_trampoline,
                    self._episode_trampoline,
                )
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

    def _in_thread(
        self, name: str, work: Callable[[], T], token: object | None = None
    ) -> RobotFuture[T]:
        """Run `work` on a thread of its own, and return a future of what it
        returns. `token`, a handle `_take` held for it, is given back as soon
        as `work` returns, before the future finishes.

        Cancelling the future stops waiting for `work`, not `work` itself: a
        call already in the library goes on until it returns, and its outcome
        is dropped.
        """
        future: RobotFuture[T] = RobotFuture()

        def run() -> None:
            try:
                value = work()
            except BaseException as error:
                if token is not None:
                    self._give_back(token)
                future._fail(error)
            else:
                if token is not None:
                    self._give_back(token)
                future._resolve(value)

        threading.Thread(target=run, name=f"reactor-robot-{name}", daemon=True).start()
        return future

    def _call(self, what: str, name: str, work: Callable[[int], T]) -> RobotFuture[T]:
        """Run `work` with the robot's handle on a thread of its own; see
        `_in_thread`. The handle is held from now until `work` returns, so a
        close meanwhile leaves it to `work`, and never waits for it.

        Raises:
            RobotClosedError: The robot is closed or not connected.
        """
        token, handle = self._take()
        try:
            held = self._require_handle(what, handle)
        except BaseException:
            self._give_back(token)
            raise
        return self._in_thread(name, lambda: work(held), token)

    def _require_handle(self, what: str, handle: Any = _UNSET) -> int:
        """`handle`, by default the robot's, refused when there is none."""
        if handle is _UNSET:
            handle = self._handle
        if handle is None:
            raise RobotClosedError(f"{what}: the robot is closed or not connected")
        return cast(int, handle)

    @property
    def session_id(self) -> str | None:
        """The id of the session the robot is connected to, for an `Operator`
        to join; None once the robot is closed or its session has ended.

        Raises:
            RobotError: The library predates this accessor.
        """
        lib = self._lib
        with self._maybe_lease() as handle:
            if handle is None:
                return None
            self._require_accessors("session_id")
            ptr = lib.reactor_robot_session_id(ctypes.c_void_p(handle))
        if not ptr:
            return None
        try:
            return ctypes.string_at(ptr).decode("utf-8")
        finally:
            lib.reactor_robot_free_string(ctypes.c_void_p(ptr))

    @property
    def media_received(self) -> MediaReceived:
        """The media the robot received since it connected.

        Raises:
            RobotClosedError: The robot is closed.
            RobotError: The library predates this accessor.
        """
        self._require_accessors("media_received")
        video = ctypes.c_uint64()
        audio = ctypes.c_uint64()
        with self._lease("media_received") as handle:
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
                f"{name} needs a newer libreactor_robot than the one loaded",
            )

    def _require_episodes(self, name: str) -> None:
        if not _ffi.has_robot_episodes(self._lib):
            raise RobotError(
                _ffi.ROBOT_INVALID_ARGUMENT,
                f"{name} needs a newer libreactor_robot than the one loaded",
            )

    def capture(self) -> Capture:
        """Start a capture stamped now on the robot's clock.

        Raises:
            RobotClosedError: The robot is closed.
        """
        with self._lease("capture()") as handle:
            ptr = self._lib.reactor_robot_capture_begin(ctypes.c_void_p(handle))
        if not ptr:
            raise RobotError(_ffi.ROBOT_INVALID_ARGUMENT, "could not begin a capture")
        return Capture(self, ptr)

    def send(self, capture: Capture) -> RobotFuture[Actions | None]:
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
        In stepped mode the future gives None when the step worked and has no
        actions: the policy's ``generate()`` returned none, as one with nothing
        new to play does, or the episode ended before the chunk was sent.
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
            RobotClosedError: The robot is closed.
            RuntimeError: The capture was already sent or released.
        """
        if capture._robot is not self:
            raise ValueError("send(): the capture belongs to another robot")
        lib = self._lib
        error = ctypes.c_void_p()
        future: RobotFuture[Actions | None] = RobotFuture()
        with self._lease("send()") as handle:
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
    ) -> RobotFuture[Actions | None]:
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
        elif outcome == _ffi.PENDING_NO_ACTIONS:
            future._resolve(None)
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
        one of an earlier episode, still on its way or waiting for the
        callback, is dropped. So are the rows of one that `execute` plays.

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
            RobotClosedError: The robot is closed.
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
        with self._lease("start_episode()") as handle:
            status = lib.reactor_robot_start_episode(
                ctypes.c_void_p(handle), start, ctypes.byref(episode_id), ctypes.byref(error)
            )
        _check(lib, status, error)
        # Now, not once the actions thread hears it: this thread may dispatch
        # first.
        self._episodes.started(int(episode_id.value), reply=True)
        return Episode(
            id=int(episode_id.value),
            task=task,
            seed=seed,
            metadata=dict(metadata) if metadata is not None else {},
            _robot=self,
        )

    def run_episode(
        self, episode: Episode, max_steps: int | None = None
    ) -> RobotFuture[EpisodeSummary]:
        """Run `episode` until it ends, on a thread of its own; returns a
        future of how it turned out, to await or to block on with
        ``result(timeout)``.

        It ends by the model (its step limit, a reset), by another client (an
        operator declaring success or failure), or by the robot: once the
        robot handed on `max_steps` chunks of it, it ends it with
        `end_episode`, which the model reports as aborted. With `max_steps`
        None, only the model or another client ends it. An episode that
        already ended, if it is the newest that did, finishes at once.

        It runs without holding the robot: captures sent from another thread,
        or from the actions callback, are what make the policy step meanwhile.
        `close()` ends it with `NotConnectedError`. Cancelling the future stops
        waiting for it; the episode goes on.

        Args:
            episode: The episode, as `start_episode` returned it.
            max_steps: The most chunks of it to hand on before ending it; 0 or
                more, or None for no limit of the robot's own.

        The future fails with:
            InvalidArgumentError: `episode` neither runs nor is the newest that
                ended.
            NotConnectedError: The robot is not connected, or lost its session
                before the episode ended.
            RobotError: Ending it at `max_steps` failed.

        Raises:
            InvalidArgumentError: `max_steps` is negative.
            RobotError: The library predates episode runs.
            RobotClosedError: The robot is closed.
        """
        if not _ffi.has_robot_episode_runs(self._lib):
            raise RobotError(
                _ffi.ROBOT_INVALID_ARGUMENT,
                "run_episode() needs a newer libreactor_robot than the one loaded",
            )
        if max_steps is not None and max_steps < 0:
            raise InvalidArgumentError(
                _ffi.ROBOT_INVALID_ARGUMENT, f"max_steps must be 0 or more, got {max_steps}"
            )
        lib = self._lib
        with self._lease("run_episode()") as handle:
            run = lib.reactor_robot_episode_run(
                ctypes.c_void_p(handle),
                ctypes.c_uint64(episode.id),
                ctypes.c_int64(-1 if max_steps is None else max_steps),
            )
        if not run:
            raise RobotError(_ffi.ROBOT_CORE_ERROR, "could not run the episode")

        def wait() -> EpisodeSummary:
            # The run holds the robot on its own: no handle is held meanwhile.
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
                raw = json.loads(ctypes.string_at(cast(int, result.value)).decode())
            finally:
                lib.reactor_robot_free_string(result)
            return EpisodeSummary(
                episode=episode,
                result=str(raw["result"]),
                steps=int(raw["steps"]),
                duration_ms=float(raw["duration_ms"]),
                reached_max_steps=bool(raw["reached_max_steps"]),
            )

        return self._in_thread("run-episode", wait)

    def episode_steps(self, episode: Episode | int) -> RobotFuture[list[EpisodeStep]]:
        """The steps of `episode` the model still keeps, in order, read from
        its step results on a thread of its own; returns a future of them.

        The model must save step results. It keeps each step for 300 s from
        when it was saved, so read an episode while it runs or shortly after,
        and before `close()`; `record_episode` keeps them for longer. A step
        whose ``generate()`` raised keeps nothing and is left out. The HTTP
        requests hold no lock of the robot, so its other calls go on
        meanwhile.

        The future fails with:
            NotConnectedError: The robot never connected.
            RobotError: The session has no step results (the model keeps
                none, or they aged out), or a request failed.

        Raises:
            RobotClosedError: The robot is closed.
        """
        episode_id = episode.id if isinstance(episode, Episode) else int(episode)
        lib = self._lib

        def read(handle: int) -> list[EpisodeStep]:
            steps = ctypes.c_void_p()
            error = ctypes.c_void_p()
            status = lib.reactor_robot_episode_steps(
                ctypes.c_void_p(handle),
                ctypes.c_uint64(episode_id),
                ctypes.byref(steps),
                ctypes.byref(error),
            )
            _check(lib, status, error)
            try:
                raw = json.loads(ctypes.string_at(cast(int, steps.value)).decode())
            finally:
                lib.reactor_robot_free_string(steps)
            return [EpisodeStep._from_json(step) for step in raw]

        return self._call("episode_steps()", "episode-steps", read)

    def record_episode(
        self, episode: Episode | int, path: str | Path
    ) -> RobotFuture[EpisodeRecording]:
        """Copy every file the steps of `episode` kept into the directory
        `path`, which must not exist or be empty, on a thread of its own;
        returns a future of the recording.

        The directory holds ``recording.json``, ``episode.json`` (with how the
        episode ended, when the robot heard it end) and one folder per step
        under ``steps/``, and outlives the model's step results, which it
        keeps 300 s. ``reactor-robot export`` turns it into a LeRobot dataset
        or an MCAP file. The HTTP requests hold no lock of the robot, so its
        other calls go on meanwhile.

        The future fails with:
            InvalidArgumentError: `path` holds anything; nothing is written.
            NotConnectedError: The robot never connected.
            RobotError: The episode has no step left, a request failed, or
                writing failed; `path` may then hold part of the recording.

        Raises:
            RobotClosedError: The robot is closed.
        """
        episode_id = episode.id if isinstance(episode, Episode) else int(episode)
        lib = self._lib
        target = str(path).encode()

        def record(handle: int) -> EpisodeRecording:
            recording = ctypes.c_void_p()
            error = ctypes.c_void_p()
            status = lib.reactor_robot_episode_record(
                ctypes.c_void_p(handle),
                ctypes.c_uint64(episode_id),
                target,
                ctypes.byref(recording),
                ctypes.byref(error),
            )
            _check(lib, status, error)
            try:
                raw = json.loads(ctypes.string_at(cast(int, recording.value)).decode())
            finally:
                lib.reactor_robot_free_string(recording)
            return EpisodeRecording(
                path=Path(raw["path"]),
                session_id=str(raw["session_id"]),
                episode=dict(raw["episode"]),
                cameras=[str(c) for c in raw["cameras"]],
                steps=[int(n) for n in raw["steps"]],
            )

        return self._call("record_episode()", "record-episode", record)

    def run_episodes(
        self,
        task: str | None,
        count: int,
        before_each: Callable[[int], object] | None = None,
        max_steps: int | None = None,
    ) -> RobotFuture[list[EpisodeSummary]]:
        """Run `count` episodes of `task` in a row, on a thread of its own;
        returns a future of how each turned out, in order: for an evaluation::

            results = robot.run_episodes("pick the cube", 10, reset_scene, max_steps=200).result()
            print(sum(r.result == "success" for r in results), "of", len(results))

        Before each, `before_each` is called with its index, from 0, to set
        the scene, on the run's thread; the episode starts once it returns.
        Each then runs as `run_episode` runs it, for at most `max_steps` steps.
        The run holds no lock of the robot: captures sent from another thread,
        or from the actions callback, are what make the policy step.

        However the run stops early, by an error, a cancel or Ctrl-C, it
        attempts to end the episode in progress as aborted. If ending it fails,
        the original run error is preserved and the episode may remain running.
        The exception raised then has the episodes that finished before it as
        its ``finished`` attribute, a list of `EpisodeSummary`::

            try:
                results = robot.run_episodes("pick the cube", 10, reset_scene).result()
            except Exception as error:
                results = error.finished

        Cancelling the future cancels the run, which attempts to abort the
        episode in progress. Ctrl-C while ``result()`` waits does the same,
        waits until the abort attempt finishes, and is raised again, with
        ``finished``.

        The future fails with:
            KeyboardInterrupt: Ctrl-C cancelled the run, while ``result()``
                waited.
            Exception: The first error of `before_each`, `start_episode` or
                `run_episode`; the episodes after it are not run, and one
                `before_each` interrupted is never started.

        Raises:
            ValueError: `count` is negative.
            InvalidArgumentError: `max_steps` is negative.
            RobotClosedError: The robot is closed.
        """
        if count < 0:
            raise ValueError(f"run_episodes(): count must be 0 or more, got {count}")
        future = _EpisodesFuture()
        if count == 0:
            future._resolve([])
            future._settled.set()
            return future
        if not _ffi.has_robot_episodes_runs(self._lib):
            raise RobotError(
                _ffi.ROBOT_INVALID_ARGUMENT,
                "run_episodes() needs a newer libreactor_robot than the one loaded",
            )
        if max_steps is not None and max_steps < 0:
            raise InvalidArgumentError(
                _ffi.ROBOT_INVALID_ARGUMENT, f"max_steps must be 0 or more, got {max_steps}"
            )
        # The loop runs in the library; before_each runs on the run's thread,
        # inside the wait. What it raises stops the loop, and the future fails
        # with it as is.
        raised: list[BaseException] = []

        def call(index: int, _error_out: Any, _user_data: Any) -> int:
            try:
                if before_each is not None:
                    before_each(index)
                return 0
            except BaseException as error:
                raised.append(error)
                return 1

        trampoline = _ffi.ROBOT_BEFORE_EACH_FN(call)
        start = json.dumps({} if task is None else {"task": task}).encode()
        lib = self._lib
        run = ctypes.c_void_p()
        error = ctypes.c_void_p()
        with self._lease("run_episodes()") as handle:
            status = lib.reactor_robot_episodes_run(
                ctypes.c_void_p(handle),
                start,
                count,
                ctypes.c_int64(-1 if max_steps is None else max_steps),
                trampoline,
                None,
                ctypes.byref(run),
                ctypes.byref(error),
            )
        _check(lib, status, error)
        native = ctypes.c_void_p(run.value)
        # A cancel, from any thread, has the library abort the episode in
        # progress; the wait then returns with the episodes that finished.
        future._on_cancel(lambda: lib.reactor_episodes_run_cancel(native))

        # `callback` keeps the trampoline alive for as long as the library may
        # call it: until the wait returns.
        def wait(callback: Any = trampoline) -> list[EpisodeSummary]:
            # The run holds the robot on its own: no handle is held meanwhile,
            # and close() from another thread ends the wait.
            results = ctypes.c_void_p()
            failure = ctypes.c_void_p()
            try:
                status = lib.reactor_episodes_run_wait(
                    native, ctypes.c_int64(-1), ctypes.byref(results), ctypes.byref(failure)
                )
            finally:
                future._on_cancel(None)
                lib.reactor_episodes_run_free(native)
            finished = self._finished_episodes(lib, results, task)
            future._finished = finished
            if raised:
                _free_error(lib, failure)
                raised[0].finished = finished  # type: ignore[attr-defined]
                raise raised[0]
            try:
                _check(lib, status, failure)
            except RobotError as stopped:
                stopped.finished = finished  # type: ignore[attr-defined]
                raise
            return finished

        def run_and_settle() -> list[EpisodeSummary]:
            try:
                return wait()
            finally:
                future._settled.set()

        threading.Thread(
            target=_settle_into,
            args=(future, run_and_settle),
            name="reactor-robot-run-episodes",
            daemon=True,
        ).start()
        return future

    def _finished_episodes(
        self, lib: Any, results: ctypes.c_void_p, task: str | None
    ) -> list[EpisodeSummary]:
        """The episodes a run of episodes stored in `results`, which it frees;
        none when it stored nothing."""
        if not results.value:
            return []
        try:
            raw = json.loads(ctypes.string_at(cast(int, results.value)).decode())
        finally:
            lib.reactor_robot_free_string(results)
            results.value = None
        return [
            EpisodeSummary(
                episode=Episode(
                    id=int(summary["episode_id"]),
                    task=task,
                    seed=None,
                    metadata={},
                    _robot=self,
                ),
                result=str(summary["result"]),
                steps=int(summary["steps"]),
                duration_ms=float(summary["duration_ms"]),
                reached_max_steps=bool(summary["reached_max_steps"]),
            )
            for summary in raw
        ]

    def end_episode(
        self,
        episode: Episode | int,
        result: EpisodeResult | None = None,
        detail: str | None = None,
        *,
        aborted: bool = False,
    ) -> RobotFuture[bool]:
        """End `episode` with how it turned out, if it still runs, on a thread
        of its own; returns a future of whether this call ended it.

        A round trip to the model, which holds no lock of the robot: `stop()`,
        `send()` and the robot's other calls go on meanwhile. Once the future
        finished, the actions callback gets no chunk of the episode.

        Args:
            episode: The episode, or its id.
            result: ``"success"``, ``"failure"`` or ``"aborted"``; None, the
                default, is recorded as ``aborted``.
            detail: Free text about the result, for a person to read.
            aborted: The same as `result` ``"aborted"``.

        The future's value is True when this call ended it; False when it no
        longer ran (the model's step limit, another client or a reset ended
        it), and nothing was sent, so an episode started since is never ended
        in its place. It fails with:
            NotConnectedError: The robot has not joined its session.
            RobotError: The model refused, or the robot's role may not end
                episodes.

        Raises:
            InvalidArgumentError: A result other than the three above, one
                given next to `aborted`, or a detail that is not a string.
            RobotError: The library predates episodes, or a result or a detail
                was given and it predates those.
            RobotClosedError: The robot is closed.
        """
        self._require_episodes("end_episode()")
        episode_id = episode.id if isinstance(episode, Episode) else int(episode)
        declared = _episode_end(result, detail, aborted)
        lib = self._lib
        if declared is not None and not _ffi.has_robot_end_episode_with(lib):
            raise RobotError(
                _ffi.ROBOT_INVALID_ARGUMENT,
                "end_episode() with a result or a detail needs a newer "
                "libreactor_robot than the one loaded",
            )

        def end(handle: int) -> bool:
            ended = ctypes.c_int()
            error = ctypes.c_void_p()
            if declared is None:
                status = lib.reactor_robot_end_episode(
                    ctypes.c_void_p(handle),
                    ctypes.c_uint64(episode_id),
                    ctypes.c_int(1 if aborted else 0),
                    ctypes.byref(ended),
                    ctypes.byref(error),
                )
            else:
                status = lib.reactor_robot_end_episode_with(
                    ctypes.c_void_p(handle),
                    ctypes.c_uint64(episode_id),
                    declared,
                    ctypes.byref(ended),
                    ctypes.byref(error),
                )
            _check(lib, status, error)
            if ended.value:
                self._episodes.ended(episode_id)
            else:
                self._episodes.not_running(episode_id)
            return bool(ended.value)

        ending = self._call("end_episode()", "end-episode", end)
        self._ending = (episode_id, ending)
        return ending

    def _wait_for_end(self, episode_id: int) -> None:
        """Wait for the newest `end_episode` of episode `episode_id`, if it is
        still under way, whatever comes of it."""
        ending = self._ending
        if ending is not None and ending[0] == episode_id:
            with contextlib.suppress(Exception, concurrent.futures.CancelledError):
                ending[1].result()

    def executed(self, rows: int) -> int:
        """Tell the model the robot played `rows` rows of the newest chunk it
        received, when the robot plays its chunks itself. Most robots never
        call this.

        Which robots call it:

        ============================================  =========================
        How the robot plays each chunk                 Report to the model
        ============================================  =========================
        `execute` plays it, row by row on the clock    Sent by `execute`: do not
                                                       call this (it is refused)
        The robot plays it its own way, from           Call ``executed(rows)``
        `on_actions` or ``await robot.send(cap)``:     once the chunk is done
        a simulator stepping through the chunk, a
        controller handed the whole chunk
        ============================================  =========================

        Why it matters: a policy declared with ``trigger = "executed"`` takes
        its next observation only once the robot reports the chunk before it,
        so that it never plans from an observation taken while the robot was
        still moving. A robot that plays its chunks itself and never reports
        gets one chunk, and then waits. A policy without that trigger does not
        wait; it reads the rows reported on its next observation
        (``executed_rows``), as a policy that continues the chunk before it
        does.

        A loop that plays each chunk itself::

            cap = robot.capture()
            cap.frame("scene", read_camera())
            cap.state({"joints": read_joints()})
            actions = await robot.send(cap)
            if actions is not None:                 # None: nothing new to play
                played = env.play(actions.chunk)    # your simulator or controller
                robot.executed(played)              # then the next capture

        Call it once per chunk, after the robot is done with it and before the
        next capture. `rows` counts the rows the robot played, from the
        chunk's first row on: a chunk played to its end is
        ``len(actions.chunk)``; one stopped early, by a new chunk, an e-stop or
        anything else, is the rows played before it stopped. It reports on the
        newest chunk the robot received; the model ignores a report for any
        older one. Never waits for the model.

        Args:
            rows: The rows played, an int of 0 or more.

        Returns:
            The step of the chunk reported, as its `Actions.step`.

        Raises:
            InvalidArgumentError: `rows` is negative or above 2**64 - 1;
                `execute` plays this robot's chunks and reports them already;
                or no chunk reached the robot yet in this session. Nothing was
                sent.
            NotConnectedError: The robot has not joined its session, or it
                disconnected. Nothing was sent.
            RobotError: The model takes no report (its robot role may not
                send ``executed``), the data channel refused it, or the library
                predates ``executed()``.
            RobotClosedError: The robot is closed.
        """
        if isinstance(rows, bool) or not isinstance(rows, int):
            raise TypeError(f"executed(): rows must be an int, not {rows!r}")
        # ctypes.c_uint64 wraps a larger int silently (2**64 becomes 0), which
        # would report a made-up count: refuse it before the conversion.
        if rows < 0 or rows > _UINT64_MAX:
            raise InvalidArgumentError(
                _ffi.ROBOT_INVALID_ARGUMENT,
                f"executed(): rows must be from 0 to {_UINT64_MAX}, not {rows}",
            )
        lib = self._lib
        if not _ffi.has_robot_executed(lib):
            raise RobotError(
                _ffi.ROBOT_INVALID_ARGUMENT,
                "executed() needs a newer libreactor_robot than the one loaded",
            )
        step = ctypes.c_uint64()
        error = ctypes.c_void_p()
        with self._lease("executed()") as handle:
            status = lib.reactor_robot_executed(
                ctypes.c_void_p(handle),
                ctypes.c_uint64(rows),
                ctypes.byref(step),
                ctypes.byref(error),
            )
        _check(lib, status, error)
        return int(step.value)

    def on_actions(
        self,
        callback: Any = _UNSET,
        *,
        loop: asyncio.AbstractEventLoop | None = None,
        maxsize: int | None = 1,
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

        Without a loop, only the newest chunk waits for `dispatch` by default:
        a newer one replaces it, so after a stall the robot acts on the newest
        chunk, never on stale ones. `dropped_actions` counts those replaced.
        Code that wants every chunk passes a larger `maxsize`, which keeps the
        newest `maxsize` chunks and drops the oldest, or None, which keeps
        them all.

        A chunk still waiting once its episode ended is dropped, except after
        the model's own step limit, where it may run until the next episode
        starts. A chunk the callback already has goes on: one that plays it row
        by row looks at `halted` itself.

        Args:
            callback: The callback, or None to stop delivery.
            loop: The event loop to run it on.
            maxsize: How many chunks wait for `dispatch` at most; 1 or more,
                or None for no limit.

        Raises:
            TypeError: `callback` is neither callable nor None, or `maxsize`
                is not an int.
            ValueError: `maxsize` is below 1.
        """
        if maxsize is not None:
            if isinstance(maxsize, bool) or not isinstance(maxsize, int):
                raise TypeError(f"on_actions(): maxsize must be an int or None, not {maxsize!r}")
            if maxsize < 1:
                raise ValueError(f"on_actions(): maxsize must be 1 or more, not {maxsize}")
        if callback is _UNSET:
            return lambda fn: self.on_actions(fn, loop=loop, maxsize=maxsize)
        self._calls.set_maxsize(maxsize)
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

    def execute(
        self,
        callback: RowCallback | None = None,
        *,
        on_error: Literal["continue", "halt"] = "continue",
    ) -> Any:
        """Play the policy's actions with `callback`, one row at a time, each
        when it is due on the robot's clock, replacing the callback before.

        Called with the callback, it sets it and returns it, so it also works
        as a decorator, ``@robot.execute``; called without, as
        ``@robot.execute(on_error="halt")``, it returns the decorator.

        Row ``i`` of a chunk is due at the chunk's ``capture_time_us`` plus
        ``i * dt_ms``. A row whose time passed before it could play is
        skipped; a chunk of a later step replaces the rows not yet played of
        the one before; a chunk of an older step is ignored. The callback
        gets an `ActionRow` on a thread of the library of its own, never the
        caller's nor the one `on_actions` uses, one row at a time, in order:
        it should hand the row to the robot and return, as one that takes
        longer than ``dt_ms`` makes the rows after it late. It plays the same
        chunks `on_actions` gets, each before that callback.

        An exception it raises is logged, and that row counts as not played:
        the ``executed`` report leaves it out. With `on_error`
        ``"continue"``, the default, the next row plays. With ``"halt"`` the
        playback halts, as `halt` does, until `resume`; `on_hold` hears the
        exception in its detail. Use it on a real robot, where a check that
        refuses one row must stop the ones after it too.

        Once every row of a chunk was reached, the robot reports to the model
        how many played, with ``executed {step, rows}``, when its role may
        send it, so a model that waits for the robot (``trigger =
        "executed"``) steps again then. The rows still queued are dropped when
        the connection is lost, and when another episode starts; as an episode
        ends, the chunk playing plays to its last row unless `halt` stops it.

        Raises:
            TypeError: `callback` is not callable.
            ValueError: `on_error` is neither ``"continue"`` nor ``"halt"``.
            RobotError: The library refused the callback.
        """
        if on_error not in ("continue", "halt"):
            raise ValueError(f'on_error must be "continue" or "halt", not {on_error!r}')
        if callback is None:

            def register(fn: R) -> R:
                self.execute(fn, on_error=on_error)
                return fn

            return register
        if not callable(callback):
            raise TypeError(f"execute(): the callback must be callable, not {callback!r}")
        with self._lock:
            first = self._execute is None
            self._execute = (callback, on_error == "halt")
            if self._handle is not None:
                if on_error == "halt":
                    self._require_halt('execute(on_error="halt")')
                if first:
                    self._give_execute(self._lib, self._handle)
        return callback

    def halt(self, detail: str | None = None, *, timeout: float | None = 0.0) -> bool:
        """Halt the playback of `execute`: drop the rows not played yet, and
        play no chunk until `resume`, across episodes, reconnects and a new
        `connect`.

        The robot stays connected, and `on_actions` still gets every chunk: a
        robot that plays its chunks from there must look at `halted` itself.

        A row the `execute` callback already has goes on, and may reach the
        robot after this returns. `timeout` waits for it, in seconds, or for as
        long as it takes with None; 0, the default, never waits. Returns True
        when no row is with the callback any more, and always False when called
        from that callback, where it never waits::

            if robot.halt("operator stop", timeout=0.5):
                arm.hold_position()

        `on_hold` hears it as ``"halted"``, with `detail`. Safe from any thread
        and, with the default `timeout`, from a signal handler. It is no
        emergency stop: it stops what the SDK plays, not the robot's motors.

        Raises:
            RobotError: The library predates this function: nothing was halted.
        """
        if not self._halt_kept:
            text = None if detail is None else str(detail).replace("\0", "")
            self._halt_detail = None if text is None else text.encode("utf-8", "replace")
        self._halt_kept = True
        with self._maybe_lease() as handle:
            if handle is None:
                return True
            self._require_halt("halt")
            quiet = ctypes.c_int()

            def halt(timeout_ms: int) -> bool:
                status = self._lib.reactor_robot_halt(
                    ctypes.c_void_p(handle), self._halt_detail, timeout_ms, ctypes.byref(quiet)
                )
                if status != _ffi.ROBOT_OK:
                    raise RobotError(status, "could not halt the playback")
                # Again, as the library has it: a resume() may have crossed it.
                self._halt_kept = True
                return bool(quiet.value)

            # Halted before `timeout` is even looked at, so a wrong one never
            # keeps the robot moving.
            if halt(0):
                return True
            if timeout is None:
                return halt(-1)
            return timeout > 0 and halt(math.ceil(min(timeout, _MAX_WAIT_S) * 1000))

    def resume(self) -> None:
        """End the halt of `halt`. Does nothing when the robot is not halted.

        The robot moves again with the first chunk computed from a capture taken
        after this call: one computed before answers a robot that may have been
        moved since. The model hears now how many rows of the newest chunk
        played, so a policy with ``trigger = "executed"`` steps again.

        Raises:
            RobotError: The library predates this function.
        """
        self._halt_kept = False
        with self._maybe_lease() as handle:
            if handle is None:
                return
            self._require_halt("resume")
            status = self._lib.reactor_robot_resume(ctypes.c_void_p(handle))
            if status != _ffi.ROBOT_OK:
                raise RobotError(status, "could not resume the playback")
            # From a signal handler or another thread, since the first line.
            self._keep_halt(self._lib, handle)

    @property
    def halted(self) -> bool:
        """Whether the playback is halted, between `halt` and `resume`."""
        with self._maybe_lease() as handle:
            if handle is None or not _ffi.has_robot_halt(self._lib):
                return self._halt_kept
            halted = ctypes.c_int()
            self._lib.reactor_robot_halted(ctypes.c_void_p(handle), ctypes.byref(halted))
            return bool(halted.value)

    def _require_halt(self, name: str) -> None:
        if not _ffi.has_robot_halt(self._lib):
            raise RobotError(
                _ffi.ROBOT_INVALID_ARGUMENT,
                f"{name} needs a newer libreactor_robot than the one loaded",
            )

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
        else that happens while the robot holds calls it again, but `halt`.
        The hold ends at the next chunk the robot gets, and the next reason
        after that starts a new one. It is where the robot comes to rest.

        Only ``"halted"`` and ``"disconnected"`` stop the rows of the chunk
        `execute` plays. A callback that must have the robot to itself calls
        ``robot.halt(timeout=...)`` first.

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

    def on_episode(
        self,
        callback: Any = _UNSET,
        *,
        loop: asyncio.AbstractEventLoop | None = None,
    ) -> Any:
        """Set the callback that hears each episode boundary of the session,
        whoever started or ended the episode, replacing the one before; None
        stops delivery.

        An episode belongs to the session: the robot starts one with
        `start_episode`, and so may an operator or an evaluation script. The
        callback gets an `Episode` when one starts, with its task, seed and
        metadata, and an `EpisodeEnded` when one ends. It is where the robot
        goes home between attempts, and where a simulator builds the scene an
        episode's metadata names::

            @robot.on_episode
            def boundary(b):
                if isinstance(b, Episode):
                    sim.reset(b.metadata["scenario"], b.seed)

        Each boundary is handed once, in the order the model sent boundaries
        and actions: an episode's start before its first chunk, the start of
        an episode the robot started itself included. Called with the
        callback, it sets it and returns it, so it also works as a decorator;
        called without, as ``@robot.on_episode(loop=loop)``, it returns the
        decorator. Set with an event loop running, or with `loop`, the
        callback runs on that loop and may be an `async def`; otherwise it
        runs on the library's actions thread, which waits for it, so the
        actions wait too. An exception it raises is logged.

        Raises:
            TypeError: `callback` is neither callable nor None.
            RuntimeError: The loaded libreactor_robot has no episode callback.
        """
        if callback is _UNSET:
            return lambda fn: self.on_episode(fn, loop=loop)
        if not _ffi.has_robot_on_episode(_ffi.get_robot_lib()):
            raise RuntimeError(
                "on_episode(): the loaded libreactor_robot has no robot episode callback; "
                "rebuild it with `cargo build -p reactor-robot-lib --release`"
            )
        if callback is None:
            self._episode_route = None
            return None
        if not callable(callback):
            raise TypeError(f"on_episode(): the callback must be callable, not {callback!r}")
        self._episode_route = (callback, loop if loop is not None else _running_loop())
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
            with self._maybe_lease() as handle:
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
            RobotClosedError: The robot is closed or not connected.
        """
        rate = _check_hz(hz) if hz is not None else self._hz
        lib = self._lib
        error = ctypes.c_void_p()
        with self._lease("start()") as handle:
            status = lib.reactor_robot_start(
                ctypes.c_void_p(handle), ctypes.c_double(rate or 0.0), ctypes.byref(error)
            )
        _check(lib, status, error)

    def stop(self) -> None:
        """Stop the robot's loop, if it runs, without waiting: no tick fires
        after the one in flight. It stops the captures, not the robot: chunks
        received or on their way still play until `halt`. Safe from any thread,
        and from a signal handler: it takes no lock, so it never waits for
        another call of the robot, even one in progress on the thread the
        handler interrupted. Does nothing on a robot closed or not running."""
        with self._maybe_lease() as handle:
            if handle is not None:
                self._lib.reactor_robot_stop(ctypes.c_void_p(handle))

    @property
    def run_stats(self) -> RunStats | None:
        """What the robot's newest run did so far; None before it ever ran,
        and once the robot is closed."""
        lib = self._lib
        out = ctypes.c_void_p()
        error = ctypes.c_void_p()
        with self._maybe_lease() as handle:
            if handle is None:
                return None
            status = lib.reactor_robot_run_stats(
                ctypes.c_void_p(handle), ctypes.byref(out), ctypes.byref(error)
            )
        _check(lib, status, error)
        try:
            raw = json.loads(ctypes.string_at(cast(int, out.value)).decode())
        finally:
            lib.reactor_robot_free_string(out)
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
        with self._maybe_lease() as handle:
            if handle is None:
                return True
            status = lib.reactor_robot_run_wait(
                ctypes.c_void_p(handle), ctypes.c_int64(0), ctypes.byref(error)
            )
        if status == _ffi.ROBOT_PENDING:
            _check(lib, _ffi.ROBOT_OK, error)
            return False
        _check(lib, status, error)
        return True

    @property
    def dropped_actions(self) -> int:
        """Chunks that waited for `dispatch` and were dropped unrun, as newer
        ones replaced them beyond the `maxsize` of `on_actions`."""
        return self._calls.dropped

    def dispatch(self, timeout: float | None = 0.0) -> int:
        """Run the actions callbacks waiting for a thread, on this one.

        For a callback set without an event loop. Waits up to `timeout` seconds
        (None: for ever) for the first actions, then runs every one already
        waiting, and returns how many ran. Threads calling it at once take
        turns: callbacks never overlap and keep the order the actions arrived
        in. Actions queued before `close()` never run.
        """
        return self._calls.dispatch(timeout)

    def _deliver(self, actions: Actions) -> None:
        route = self._route
        if route is None:
            return
        callback, loop = route
        self._calls.post(callback, actions, loop, self._episodes.admits)

    def close(self) -> None:
        """Disconnect and release the robot, or cancel its connect. Idempotent;
        the robot may connect again after.

        Stops the run, if one runs. Blocks while an actions delivery or a read
        in flight returns, then while the session ends. A call in progress on
        another thread keeps the robot until it returns: the robot is released
        then, on a thread of its own, and close() returns at once. Actions
        queued for `dispatch()` or an event loop and not run yet never run.
        Captures still open stay usable only to `close()`.
        """
        with self._lock:
            handle, self._handle = self._handle, None
            readers, self._native_readers = self._native_readers, []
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
        self._calls.close()
        self._episodes = _EpisodeGate()
        self._retire(self._lib, handle, readers)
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
