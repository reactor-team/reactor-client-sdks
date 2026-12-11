"""A robot that plays its chunks itself reports them with `Robot.executed`.

Run against `integration-tests/robot-echo`'s ``executed`` variant
(`REACTOR_ROBOT_EXECUTED_API_URL`), a policy with ``trigger = "executed"``:
it takes its next observation only once the robot reported the chunk before.

The robot here plays nothing in real time and sets no `execute`, as a
simulator stepping through each chunk does. The test shows the three things
that make `executed` necessary for it:

- the first capture is answered, as a session's first step never waits;
- a second capture is held while the robot has not reported the first chunk;
- `robot.executed(rows)` releases it, and the policy reads those rows on its
  next observation (robot-echo echoes them as ``executed_rows``).
"""

from __future__ import annotations

import asyncio
import os

from conftest import API_KEY, ROBOT_EXECUTED_API_URL, ROBOT_LOCAL, pace_session_create

from reactor_sdk.robot import Robot

MODEL_NAME = os.environ.get("REACTOR_ROBOT_EXECUTED_MODEL_NAME", "reactor/robot-echo-executed")
CAMERA = "scene"
WIDTH, HEIGHT = 64, 48
TIMEOUT_S = 30.0
# How long a held capture must stay unanswered for the test to call it held:
# many times robot-echo's step.
HELD_S = 1.5


def _frame(seq: int) -> bytes:
    return bytes((seq * 40 % 256, 0, 0)) * (WIDTH * HEIGHT)


def _capture(robot: Robot, seq: int):
    cap = robot.capture()
    cap.frame(CAMERA, _frame(seq), width=WIDTH, height=HEIGHT)
    cap.state({"seq": seq})
    return cap


async def test_a_robot_that_plays_its_chunks_itself_reports_each_with_executed() -> None:
    await pace_session_create(ROBOT_EXECUTED_API_URL)
    robot = await Robot(
        MODEL_NAME, API_KEY, api_url=ROBOT_EXECUTED_API_URL, local=ROBOT_LOCAL, cameras=[CAMERA]
    ).connect()
    try:
        # A session's first step never waits for a report.
        first = await asyncio.wait_for(robot.send(_capture(robot, 1)), TIMEOUT_S)
        assert first.extra["state"] == {"seq": 1}
        assert first.extra["executed_rows"] is None

        # The robot "plays" the chunk without execute() and has not reported
        # it yet: the policy holds the next capture.
        second_cap = _capture(robot, 2)
        second_stamp = second_cap.capture_time_us
        second = robot.send(second_cap)
        await asyncio.sleep(HELD_S)
        assert not second.done(), "the policy stepped before the robot reported the chunk"

        # The report releases it, and the policy reads the rows played.
        played = len(first.chunk)
        assert robot.executed(played) == first.step
        answer = await asyncio.wait_for(second, TIMEOUT_S)
        assert answer.capture_time_us == second_stamp
        assert answer.extra["state"] == {"seq": 2}
        assert answer.extra["executed_rows"] == played
        assert answer.step > first.step
    finally:
        await asyncio.to_thread(robot.close)
