"""A participant joins a robot's session as a role the model declares.

`reactor_robot.Participant` end to end — real `libreactor_robot`, real WebRTC
— against the reference robot policy, `reactor/robot-echo` by default
(override with `REACTOR_ROBOT_MODEL_NAME`). The model must declare a role
``viewer`` that does not step, beside ``robot`` and ``operator``, as
integration-tests/robot-echo does.

The robot streams captures of `scene`. A participant joins its session as
``viewer`` and:

- gets the commands the model's ``joined`` lists for ``viewer``: not
  ``observe``, which only a role that steps may send, and no ``join``;
- sends one of them, ``get_robot_status``, and gets the model's reply;
- is refused ``observe`` by the library, before anything is sent;
- watches `scene` and gets each step's actions, in order, each answering a
  capture the robot sent.

A second participant that asks for ``robot``, a role that steps, is refused at
connect.
"""

from __future__ import annotations

import asyncio
import os
from typing import Any

import pytest
from conftest import API_KEY, ROBOT_API_URL, ROBOT_LOCAL, pace_session_create, wait_until

from reactor_robot import (
    CommandNotAllowedError,
    OperatorActions,
    Participant,
    Robot,
    RobotError,
    fetch_jwt,
)

MODEL_NAME = os.environ.get("REACTOR_ROBOT_MODEL_NAME", "reactor/robot-echo")
CAMERA = "scene"
ROLE = "viewer"
WIDTH, HEIGHT = 64, 48
HZ = 30
WANTED_ACTIONS = 10
TIMEOUT_S = 90.0


def _frame(seq: int) -> bytes:
    """A solid RGB8 frame whose colour changes with `seq`."""
    return bytes((seq % 256, (seq * 7) % 256, (seq * 13) % 256)) * (WIDTH * HEIGHT)


def _token(session_id: str) -> str | None:
    """A token bound to the robot's session; none against a local runtime."""
    if ROBOT_LOCAL:
        return None
    assert API_KEY is not None
    return fetch_jwt(API_KEY, ROBOT_API_URL, sessions=[session_id])


async def test_a_participant_joins_as_a_role_of_the_model() -> None:
    await pace_session_create(ROBOT_API_URL)
    robot = await Robot(
        MODEL_NAME, API_KEY, api_url=ROBOT_API_URL, local=ROBOT_LOCAL, cameras=[CAMERA]
    ).connect()
    viewer: Participant | None = None
    sent: set[int] = set()
    received: list[OperatorActions] = []
    try:

        async def stream() -> None:
            seq = 0
            while True:
                with robot.capture() as cap:
                    cap.frame(CAMERA, _frame(seq), width=WIDTH, height=HEIGHT)
                    cap.state({"seq": seq})
                    sent.add(cap.capture_time_us)
                    robot.send(cap)
                seq += 1
                await asyncio.sleep(1 / HZ)

        streamer = asyncio.create_task(stream())
        try:
            session_id = robot.session_id
            assert session_id, "a connected robot has a session"
            token = await asyncio.to_thread(_token, session_id)
            viewer = await asyncio.to_thread(
                Participant.connect,
                session_id,
                token,
                role=ROLE,
                api_url=ROBOT_API_URL,
                local=ROBOT_LOCAL,
            )
            assert viewer.role == ROLE

            commands = viewer.commands
            assert "get_robot_status" in commands, commands
            assert "observe" not in commands and "join" not in commands, commands

            reply = await asyncio.to_thread(viewer.send_command, "get_robot_status")
            assert reply is not None and reply["type"] == "robot_status", reply

            with pytest.raises(CommandNotAllowedError, match="observe"):
                await asyncio.to_thread(viewer.send_command, "observe", {})

            actions = viewer.actions(maxsize=WANTED_ACTIONS * 2)
            watched = await asyncio.to_thread(viewer.watch, [CAMERA])
            assert watched == (f"{CAMERA}_view",)

            async def collect() -> None:
                async for a in actions:
                    received.append(a)
                    if len(received) >= WANTED_ACTIONS:
                        return

            collector = asyncio.create_task(collect())
            try:
                await wait_until(lambda: collector.done() or streamer.done(), timeout=TIMEOUT_S)
                if streamer.done():
                    streamer.result()  # what stopped the stream: a send that failed
                collector.result()
            finally:
                collector.cancel()
                await asyncio.gather(collector, return_exceptions=True)
                await actions.aclose()

            # A role that steps is a robot's: the library refuses it here.
            stepper: Any = None
            with pytest.raises(RobotError, match="robot"):
                stepper = await asyncio.to_thread(
                    Participant.connect,
                    session_id,
                    token,
                    role="robot",
                    api_url=ROBOT_API_URL,
                    local=ROBOT_LOCAL,
                )
            assert stepper is None
        finally:
            streamer.cancel()
            await asyncio.gather(streamer, return_exceptions=True)
    finally:
        if viewer is not None:
            await asyncio.to_thread(viewer.close)
        await asyncio.to_thread(robot.close)

    assert len(received) >= WANTED_ACTIONS
    steps = [a.step for a in received]
    assert steps == sorted(steps) and len(set(steps)) == len(steps), steps
    for a in received:
        assert a.capture_time_us in sent, (
            f"step {a.step}: {a.capture_time_us} is not the stamp of a capture sent"
        )
