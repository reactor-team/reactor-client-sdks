"""The episodes an operator follows: the boundaries the library hands over,
and the stream `Operator.episodes()` hands each episode out through, with its
actions.

The stream is libreactor_robot's (``reactor_operator_episodes``): which
actions go to which episode, which are left out and which are dropped is
decided there, in the order the model sent them. This module only takes what
the library holds, on the event loop, when the library says there is
something to take.
"""

from __future__ import annotations

import asyncio
import ctypes
import json
import logging
from collections.abc import Mapping
from typing import Any

from reactor_sdk import _ffi

from ._errors import _check
from ._operator_stream import OperatorActions
from ._robot import _WEDGED, Episode, EpisodeEnded

_log = logging.getLogger("reactor_sdk.robot")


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


def _take_string(lib: Any, ptr: ctypes.c_void_p) -> bytes | None:
    """The string the library stored at `ptr`, released; None for NULL."""
    if not ptr.value:
        return None
    try:
        return ctypes.string_at(ptr.value)
    finally:
        lib.reactor_robot_free_string(ptr)


def _pending(lib: Any, status: int, error: ctypes.c_void_p) -> bool:
    """Whether a take found nothing yet, releasing its message if so."""
    if status != _ffi.ROBOT_PENDING:
        return False
    _take_string(lib, error)
    return True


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

    def __init__(self, episode: Episode, stream: _EpisodesStream, handle: int) -> None:
        self.episode = episode
        # Its wake-ups come through the stream's: kept alive with it.
        self._stream = stream
        self._lib = stream._lib
        self._handle: int | None = handle
        self._ended: EpisodeEnded | None = None

    @property
    def ended(self) -> EpisodeEnded | None:
        """How it ended, once the model announced it; None until then, and
        when the operator closed or the next episode started before its end
        was heard."""
        if self._ended is None and self._handle is not None:
            out = ctypes.c_void_p()
            error = ctypes.c_void_p()
            status = self._lib.reactor_operator_episode_ended(
                ctypes.c_void_p(self._handle), ctypes.byref(out), ctypes.byref(error)
            )
            _check(self._lib, status, error)
            raw = _take_string(self._lib, out)
            if raw is not None:
                self._ended = _ended(json.loads(raw))
        return self._ended

    def __aiter__(self) -> OperatorEpisode:
        return self

    async def __anext__(self) -> OperatorActions:
        lib = self._lib
        while self._handle is not None:
            self._stream._ready.clear()
            actions = ctypes.POINTER(_ffi.ReactorOperatorActions)()
            error = ctypes.c_void_p()
            status = lib.reactor_operator_episode_next(
                ctypes.c_void_p(self._handle), 0, ctypes.byref(actions), ctypes.byref(error)
            )
            if _pending(lib, status, error):
                await self._stream._ready.wait()
                continue
            _check(lib, status, error)
            if not actions:
                break
            try:
                return OperatorActions._from_joined(actions.contents)
            finally:
                lib.reactor_operator_actions_free(actions)
        raise StopAsyncIteration

    def __del__(self) -> None:
        handle, self._handle = self._handle, None
        if handle is not None:
            try:
                self._lib.reactor_operator_episode_free(ctypes.c_void_p(handle))
            except Exception:
                pass

    def __repr__(self) -> str:
        return f"OperatorEpisode(episode={self.episode!r}, ended={self.ended!r})"


class _EpisodesStream:
    """The async iterator `Operator.episodes()` returns: a thin adapter over
    the library's episode stream.

    The library calls the ready callback, on its own thread, whenever a take
    on the stream or on one of its episodes may give something; the callback
    wakes the takes waiting on the stream's event loop, which then take
    without waiting.
    """

    def __init__(
        self,
        lib: Any,
        operator: int | None,
        maxsize: int,
        loop: asyncio.AbstractEventLoop,
    ) -> None:
        """A stream of `operator`, a live handle held under the operator's
        lock, or an ended stream when it is None."""
        self._lib = lib
        self._handle: int | None = None
        self._ready = asyncio.Event()
        ready = self._ready

        def wake(_user_data: Any) -> None:
            # On the library's thread: never raise into it.
            try:
                loop.call_soon_threadsafe(ready.set)
            except RuntimeError:
                _log.debug("an episode arrived after the event loop closed")

        self._trampoline = _ffi.OPERATOR_EPISODES_READY_FN(wake)
        if operator is None:
            return
        handle = ctypes.c_void_p()
        error = ctypes.c_void_p()
        status = lib.reactor_operator_episodes(
            ctypes.c_void_p(operator),
            maxsize,
            self._trampoline,
            None,
            ctypes.byref(handle),
            ctypes.byref(error),
        )
        _check(lib, status, error)
        self._handle = handle.value

    def __aiter__(self) -> _EpisodesStream:
        return self

    async def __anext__(self) -> OperatorEpisode:
        lib = self._lib
        while self._handle is not None:
            self._ready.clear()
            episode = ctypes.c_void_p()
            started = ctypes.c_void_p()
            error = ctypes.c_void_p()
            status = lib.reactor_operator_episodes_next(
                ctypes.c_void_p(self._handle),
                0,
                ctypes.byref(episode),
                ctypes.byref(started),
                ctypes.byref(error),
            )
            if _pending(lib, status, error):
                await self._ready.wait()
                continue
            _check(lib, status, error)
            raw = _take_string(lib, started)
            if not episode.value:
                break
            assert raw is not None, "the library hands an episode over with its start"
            boundary = _boundary(raw)
            assert isinstance(boundary, Episode)
            return OperatorEpisode(boundary, self, episode.value)
        raise StopAsyncIteration

    async def aclose(self) -> None:
        """Stop receiving episodes; the episode running stops receiving
        actions, and those not taken are dropped."""
        self._free()

    def _free(self) -> None:
        handle, self._handle = self._handle, None
        if handle is None:
            return
        if self._lib.reactor_operator_episodes_free(ctypes.c_void_p(handle)) != 0:
            # The library may still call it: keep it alive for good.
            _WEDGED.append(self._trampoline)
            _log.warning("episode stream closed while its ready callback was still running")
        # Takes waiting see the stream is gone.
        self._ready.set()

    def __del__(self) -> None:
        try:
            self._free()
        except Exception:
            pass
