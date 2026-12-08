"""An operator ends the episode a robot runs, and the robot sees the end; an
operator starts one too, and follows each with its actions.

`reactor_robot.Robot` and `reactor_robot.Operator` end to end — real
`libreactor_ffi`, real WebRTC — against a variant of the reference robot
policy with explicit episodes, `reactor/robot-echo-episodes` by default
(override with `REACTOR_ROBOT_EPISODES_MODEL_NAME`), in a streamed session.
The model must run its policy only inside an episode a client starts with
`start_episode`, take `end_episode` with an `outcome` and a `reason` from any
role, and announce each boundary to every client.

The robot streams captures of `scene` plus a state the whole time. Then:

- the robot starts an episode and runs it, with nothing that would end it on
  its own; the operator, which joined the robot's session, gets the episode
  from `Operator.episodes()` with its actions, and ends it as a success. The
  robot's run returns with that outcome, the operator's reason, and the
  episode's steps;
- the operator starts a second episode, gets its actions, and ends it as a
  failure; the robot, which handed on chunks of it, sees that end too;
- `on_episode` heard the four boundaries in order, and every chunk either
  side got names one of the two episodes.
"""

from __future__ import annotations

import asyncio
import os
from typing import Any

from conftest import API_KEY, LOCAL, ROBOT_EPISODES_API_URL, pace_session_create, wait_until

from reactor_robot import (
    Actions,
    Episode,
    EpisodeEnded,
    Operator,
    OperatorActions,
    OperatorEpisode,
    Robot,
)
from reactor_sdk._auth import fetch_jwt

MODEL_NAME = os.environ.get("REACTOR_ROBOT_EPISODES_MODEL_NAME", "reactor/robot-echo-episodes")
CAMERA = "scene"
WIDTH, HEIGHT = 64, 48
HZ = 30
# Enough steps to show the policy runs in each episode, few enough to arrive
# in seconds.
WANTED_ACTIONS = 5
TIMEOUT_S = 90.0


def _frame(seq: int) -> bytes:
    """A solid RGB8 frame whose colour changes with `seq`."""
    return bytes((seq % 256, (seq * 7) % 256, (seq * 13) % 256)) * (WIDTH * HEIGHT)


def _operator_token(session_id: str) -> str | None:
    """A token bound to the robot's session, which joining it needs; none
    against a local runtime, which skips auth."""
    if LOCAL:
        return None
    assert API_KEY is not None
    return fetch_jwt(API_KEY, ROBOT_EPISODES_API_URL, sessions=[session_id])


async def _take(episode: OperatorEpisode, count: int) -> list[OperatorActions]:
    """The first `count` actions of `episode`, or fewer if it ends first."""
    taken: list[OperatorActions] = []

    async def take() -> None:
        async for a in episode:
            taken.append(a)
            if len(taken) >= count:
                return

    await asyncio.wait_for(take(), timeout=TIMEOUT_S)
    return taken


async def _rest(episode: OperatorEpisode) -> list[OperatorActions]:
    """The actions of `episode` not taken yet, up to its end."""

    async def rest() -> list[OperatorActions]:
        return [a async for a in episode]

    return await asyncio.wait_for(rest(), timeout=TIMEOUT_S)


async def test_an_operator_ends_the_robots_episode_and_the_robot_sees_the_end() -> None:
    await pace_session_create(ROBOT_EPISODES_API_URL)
    robot = await asyncio.to_thread(
        Robot.connect,
        MODEL_NAME,
        API_KEY,
        api_url=ROBOT_EPISODES_API_URL,
        local=LOCAL,
        cameras=[CAMERA],
    )
    operator: Operator | None = None
    robot_actions: list[Actions] = []
    boundaries: list[Episode | EpisodeEnded] = []
    robot.on_actions(robot_actions.append)
    try:

        async def stream() -> None:
            seq = 0
            while True:
                with robot.capture() as cap:
                    cap.frame(CAMERA, _frame(seq), width=WIDTH, height=HEIGHT)
                    cap.state({"seq": seq})
                    robot.send(cap)
                seq += 1
                await asyncio.sleep(1 / HZ)

        streamer = asyncio.create_task(stream())
        try:
            session_id = robot.session_id
            assert session_id, "a connected robot has a session"
            token = await asyncio.to_thread(_operator_token, session_id)
            operator = await asyncio.to_thread(
                Operator.connect, session_id, token, api_url=ROBOT_EPISODES_API_URL, local=LOCAL
            )
            operator.on_episode(boundaries.append)
            episodes = operator.episodes()

            # The robot starts an episode and runs it; the operator ends it.
            first = await asyncio.to_thread(robot.start_episode, task="pick the cube")
            run = asyncio.create_task(asyncio.to_thread(first.run))
            op_first = await asyncio.wait_for(episodes.__anext__(), timeout=TIMEOUT_S)
            assert op_first.episode.id == first.id
            assert op_first.episode.task == "pick the cube"
            taken = await _take(op_first, WANTED_ACTIONS)
            assert len(taken) == WANTED_ACTIONS, "the policy runs in the robot's episode"
            assert not run.done(), "nothing but the operator ends the robot's episode"

            ended = await asyncio.to_thread(
                operator.end_episode, "success", reason="cube in the bin"
            )
            assert ended is not None
            assert (ended.id, ended.outcome, ended.reason) == (
                first.id,
                "success",
                "cube in the bin",
            )
            result = await asyncio.wait_for(run, timeout=TIMEOUT_S)
            assert result.episode.id == first.id
            assert result.outcome == "success", "the robot sees the operator's end"
            assert not result.reached_max_steps
            assert result.steps == ended.steps >= WANTED_ACTIONS
            taken += await _rest(op_first)
            assert op_first.ended == ended
            assert {a.episode_id for a in taken} == {first.id}

            # The operator starts one, and ends it as a failure.
            second = await asyncio.to_thread(operator.start_episode, task="place it")
            assert second.id > first.id
            op_second = await asyncio.wait_for(episodes.__anext__(), timeout=TIMEOUT_S)
            assert op_second.episode.id == second.id
            taken = await _take(op_second, WANTED_ACTIONS)
            assert len(taken) == WANTED_ACTIONS
            await wait_until(
                lambda: any(a.episode_id == second.id for a in robot_actions), timeout=TIMEOUT_S
            )
            ended = await asyncio.to_thread(operator.end_episode, "failure")
            assert ended is not None and (ended.id, ended.outcome) == (second.id, "failure")
            result = await asyncio.to_thread(robot.run_episode, second)
            assert (result.episode.id, result.outcome) == (second.id, "failure")
            await _rest(op_second)
            assert op_second.ended == ended

            # Nothing runs: there is nothing to end.
            assert await asyncio.to_thread(operator.end_episode, "success") is None
            await episodes.aclose()
            await wait_until(lambda: len(boundaries) >= 4, timeout=TIMEOUT_S)
        finally:
            streamer.cancel()
            await asyncio.gather(streamer, return_exceptions=True)
    finally:
        if operator is not None:
            await asyncio.to_thread(operator.close)
        await asyncio.to_thread(robot.close)

    heard: list[Any] = [
        (type(b).__name__, b.id, b.outcome if isinstance(b, EpisodeEnded) else None)
        for b in boundaries
    ]
    assert heard == [
        ("Episode", first.id, None),
        ("EpisodeEnded", first.id, "success"),
        ("Episode", second.id, None),
        ("EpisodeEnded", second.id, "failure"),
    ]
    assert robot_actions, "the robot got the chunks of its episodes"
    assert {a.episode_id for a in robot_actions} <= {first.id, second.id}
