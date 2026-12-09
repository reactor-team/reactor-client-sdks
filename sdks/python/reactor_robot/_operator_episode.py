"""The episodes an operator follows: the boundaries the library hands over,
and the stream `Operator.episodes()` hands each episode out through, with its
actions."""

from __future__ import annotations

import asyncio
import collections
import json
from collections.abc import Callable, Mapping
from typing import Any

from ._operator_stream import OperatorActions, _ActionsStream
from ._robot import Episode, EpisodeEnded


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
        outcome=str(data["outcome"]),
        ended_by=data.get("ended_by"),
        reason=data.get("reason"),
        steps=int(data["steps"]),
        duration_ms=float(data["duration_ms"]),
    )


class OperatorEpisode:
    """One episode, as `Operator.episodes()` hands it over, with its actions.

    Iterate over it on the event loop of `episodes()` to get the actions of
    this episode, in the order they arrived; the iteration ends once the
    episode ended, with the actions that arrived before its end. Actions of
    the episode that arrive after its end are left out::

        async for ep in op.episodes():
            async for a in ep:
                ...
            print(ep.ended.outcome)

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
