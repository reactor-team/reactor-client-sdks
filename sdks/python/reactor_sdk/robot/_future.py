"""The future every call of the robot SDK that goes over the network returns:
awaitable and blocking both."""

from __future__ import annotations

import asyncio
import concurrent.futures
import threading
from collections.abc import Callable
from typing import Any, Generic, TypeVar

T = TypeVar("T")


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
