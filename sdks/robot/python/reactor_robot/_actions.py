"""The policy's actions as the robot gets them, and the one ordered delivery
`Robot` and `Operator` both hand their callbacks through."""

from __future__ import annotations

import asyncio
import collections
import json
import logging
import math
import threading
from collections.abc import Callable, Coroutine
from dataclasses import dataclass, field
from typing import Any

from . import _ffi

_log = logging.getLogger("reactor_robot")

#: A callback a `_Dispatcher` runs: a plain function, or an `async def` one
#: when it runs on an event loop.
_Callback = Callable[[Any], Coroutine[Any, Any, None] | None]

#: A callback waiting to run: the generation it was queued in, the callback,
#: what it is called with, and what says whether it may still run.
_Call = tuple[int, _Callback, Any, Callable[[Any], bool]]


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
        capture_to_action_ms: Milliseconds from the capture on the robot to the
            runtime sending the chunk, across the robot's clock and the
            runtime's by the clock offset the robot reported. None before the
            robot reported one, and from a runtime that does not send it.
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
    # Keyword-only, so subclasses may add fields without defaults after it.
    capture_to_action_ms: float | None = field(default=None, kw_only=True)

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
            capture_to_action_ms=(
                float(raw.capture_to_action_ms) if raw.has_capture_to_action_ms else None
            ),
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


class _EpisodeGate:
    """Which chunks may still run, of those that waited for their callback in
    one session: none of an episode that is over.

    The library drops such a chunk as it arrives, but one may wait here long
    after that, so it is asked about again right before it runs. A new session
    numbers its episodes from 1 again, so it needs a new gate; `before` is the
    old one, whose chunks run until the next boundary heard.
    """

    def __init__(self, before: _EpisodeGate | None = None) -> None:
        self._lock = threading.Lock()
        self._before = before
        # The newest episode heard to start, and the newest that is over: no
        # chunk of that one, nor of one before it, runs.
        self._newest = 0
        self._over = 0.0
        # The last start the library's thread told of.
        self._heard = 0

    def admits(self, actions: Actions) -> bool:
        """Whether `actions` may still run. Always, from a model that runs no
        episodes."""
        return actions.episode_id is None or actions.episode_id > self._over

    def started(self, episode_id: int, *, reply: bool = False) -> None:
        """Episode `episode_id` runs: every one before it is over. Told by the
        library's thread, or by the `reply` to `start_episode`, which that
        thread may be behind: a start it tells of late is over already."""
        with self._lock:
            self._close_before()
            if not reply:
                if episode_id < self._heard:
                    # That thread tells of each start once, in order, so this
                    # one is numbered from 1 again: a session whose loss of the
                    # one before was not heard yet.
                    self._newest = 0
                    self._over = 0
                self._heard = episode_id
            self._newest = max(self._newest, episode_id)
            self._over = max(self._over, episode_id - 1)

    def ended(self, episode_id: int) -> None:
        """Episode `episode_id` is over."""
        with self._lock:
            self._close_before()
            self._over = max(self._over, episode_id)

    def not_running(self, episode_id: int) -> None:
        """Episode `episode_id` does not run, as the library knows: it is over
        if it ever started."""
        if episode_id <= self._newest:
            self.ended(episode_id)

    def _close_before(self) -> None:
        if self._before is not None:
            self._before._over = math.inf
            self._before = None


def _always(_argument: Any) -> bool:
    return True


class _Dispatcher:
    """Runs a client's callbacks once each, in the order their arguments
    arrived, one call at a time: on the event loop each callback was set
    with, or on whichever thread calls `dispatch` for those set without one.

    Each queued call carries the generation it was queued in; `close` moves
    to the next and drops what waits, so nothing queued before it runs after.
    A call may be queued with an `admits` too, asked right before it runs: once
    it says no, the call is dropped.

    The calls waiting for `dispatch` are kept up to `maxsize` (None: no
    limit): one more drops the oldest, counted in `dropped`.

    `what` names the callbacks in what it logs, and `late` is what it logs
    for an argument that arrives once the loop it was meant for closed.
    """

    def __init__(
        self,
        what: str = "callback",
        late: str = "a callback's argument arrived after the event loop closed; dropping it",
        maxsize: int | None = None,
    ) -> None:
        self._what = what
        self._late = late
        self._generation = 0
        # The calls waiting for dispatch(), and their bound; under `_ready`.
        self._pending: collections.deque[_Call] = collections.deque()
        self._maxsize = maxsize
        self._dropped = 0
        self._ready = threading.Condition(threading.Lock())
        # Held by the thread running dispatch(), so callbacks run one at a time.
        self._dispatch_lock = threading.Lock()
        # Touched only on the loop the calls were posted to.
        self._on_loop: collections.deque[_Call] = collections.deque()
        self._drain: asyncio.Task[None] | None = None

    @property
    def dropped(self) -> int:
        """Calls dropped from the `dispatch` queue, as newer ones replaced
        them, since it was made."""
        with self._ready:
            return self._dropped

    def set_maxsize(self, maxsize: int | None) -> None:
        """Keep at most `maxsize` calls waiting for `dispatch` (None: no
        limit); the oldest waiting beyond it are dropped now."""
        with self._ready:
            self._maxsize = maxsize
            self._trim()

    def _trim(self) -> None:
        """Drop the oldest calls waiting beyond the bound; under `_ready`."""
        self._waiting()
        while self._maxsize is not None and len(self._pending) > self._maxsize:
            self._pending.popleft()
            self._dropped += 1

    def post(
        self,
        callback: _Callback,
        argument: Any,
        loop: asyncio.AbstractEventLoop | None,
        admits: Callable[[Any], bool] = _always,
    ) -> None:
        """Queue `callback(argument)`: on `loop`, behind every call posted to
        it before, or for `dispatch` without one. From any thread. It is
        dropped if `admits(argument)` is false once its turn comes."""
        generation = self._generation
        if loop is None:
            with self._ready:
                self._pending.append((generation, callback, argument, admits))
                self._trim()
                self._ready.notify()
            return
        try:
            loop.call_soon_threadsafe(
                self._enqueue_on_loop, (generation, callback, argument, admits)
            )
        except RuntimeError:
            _log.debug(self._late)

    def _waiting(self) -> bool:
        """Whether a call waits for `dispatch`, once the oldest ones that may
        not run any more are dropped; under `_ready`."""
        while self._pending:
            _, _, argument, admits = self._pending[0]
            if admits(argument):
                return True
            self._pending.popleft()
        return False

    def _take(self, timeout: float | None) -> _Call | None:
        """The oldest call waiting for `dispatch`, waiting up to `timeout`
        seconds (None: for ever) for one; None when none came."""
        with self._ready:
            if timeout != 0:
                self._ready.wait_for(self._waiting, timeout)
            return self._pending.popleft() if self._waiting() else None

    def dispatch(self, timeout: float | None = 0.0) -> int:
        """Run the calls waiting for a thread, on this one: wait up to
        `timeout` seconds (None: for ever) for the first, then run every one
        already waiting, and return how many ran. Threads calling it at once
        take turns."""
        with self._dispatch_lock:
            ran = 0
            item = self._take(timeout)
            while item is not None:
                generation, callback, argument, _ = item
                if generation == self._generation:
                    try:
                        result = callback(argument)
                        if asyncio.iscoroutine(result):
                            result.close()
                            _log.error("async %s %r needs an event loop", self._what, callback)
                    except Exception:
                        _log.exception("error in %s %r", self._what, callback)
                    ran += 1
                item = self._take(0)
            return ran

    def close(self) -> None:
        """Drop every call queued and not run yet, for a thread or a loop; a
        call already running finishes."""
        self._generation += 1
        with self._ready:
            self._pending.clear()

    def _enqueue_on_loop(self, call: _Call) -> None:
        """On the loop: queue the call for the one task that runs callbacks
        there, so an `async def` callback finishes before the next one starts."""
        if call[0] != self._generation:
            return
        self._on_loop.append(call)
        if self._drain is None or self._drain.done():
            self._drain = asyncio.get_running_loop().create_task(self._drain_on_loop())

    async def _drain_on_loop(self) -> None:
        while self._on_loop:
            generation, callback, argument, admits = self._on_loop.popleft()
            if generation != self._generation or not admits(argument):
                continue
            try:
                result = callback(argument)
                if asyncio.iscoroutine(result):
                    await result
            except Exception:
                _log.exception("error in %s %r", self._what, callback)
