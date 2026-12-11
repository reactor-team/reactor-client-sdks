"""A Python robot built in one call runs its loop and gets actions back.

`reactor_sdk.robot.Robot(model, hz=..., cameras={...}, state=..., on_actions=...)`
end to end — real `libreactor_ffi`, real WebRTC — against the reference robot
policy, `reactor/robot-echo` by default (override with
`REACTOR_ROBOT_MODEL_NAME`). `run()` connects, ticks at `HZ`, reads the
`scene` camera and the state through the readers it was given, sends one
capture per tick under one stamp, runs the actions callback on its own
thread, and closes once the callback stops it.

The reference model returns, in each action's `extra`, the skew of each
camera's frame from the observation's stamp, and the state it paired with it.
So, per action, the skew of `scene` is zero and the state is the one the state
reader returned for that tick: the frame and the state of a tick share its
one stamp. A reader for a camera the model lacks fails the connect.
"""

from __future__ import annotations

import asyncio
import os
from typing import Any

import numpy as np
import pytest
from conftest import API_KEY, ROBOT_API_URL, ROBOT_LOCAL, pace_session_create

from reactor_sdk.robot import Actions, Robot, RunStats, UnknownCameraError

MODEL_NAME = os.environ.get("REACTOR_ROBOT_MODEL_NAME", "reactor/robot-echo")
CAMERA = "scene"
WIDTH, HEIGHT = 64, 48
HZ = 30
WANTED_ACTIONS = 10


def _frame(seq: int) -> Any:
    return np.full((HEIGHT, WIDTH, 3), seq % 256, dtype=np.uint8)


async def test_a_robot_built_in_one_call_runs_and_pairs_each_frame_with_its_state() -> None:
    await pace_session_create(ROBOT_API_URL)
    seq = {"frame": 0, "state": 0}
    received: list[Actions] = []
    robot: Robot

    def read_scene() -> Any:
        seq["frame"] += 1
        return _frame(seq["frame"])

    def read_state() -> dict[str, Any]:
        seq["state"] += 1
        return {"seq": seq["state"], "joints": [0.1, -0.1]}

    def act(actions: Actions) -> None:
        received.append(actions)
        if len(received) >= WANTED_ACTIONS:
            robot.stop()

    robot = Robot(
        MODEL_NAME,
        API_KEY,
        api_url=ROBOT_API_URL,
        local=ROBOT_LOCAL,
        hz=HZ,
        cameras={CAMERA: read_scene},
        state=read_state,
        on_actions=act,
    )
    # run() blocks: off the loop, bounded in case the model never answers.
    runner = asyncio.create_task(asyncio.to_thread(robot.run))
    try:
        stats = await asyncio.wait_for(asyncio.shield(runner), timeout=90)
    except asyncio.TimeoutError:
        robot.stop()
        await runner
        raise

    assert isinstance(stats, RunStats) and not stats.running
    assert stats.sent >= WANTED_ACTIONS
    assert robot.session_id is None, "run() closed the robot it connected"
    assert len(received) >= WANTED_ACTIONS
    stamps = [a.capture_time_us for a in received]
    assert stamps == sorted(stamps) and len(set(stamps)) == len(stamps), stamps
    for actions in received:
        assert actions.extra.get("skew_us") == {CAMERA: 0}, actions.extra
        assert set(actions.extra.get("state", {})) == {"seq", "joints"}, actions.extra


async def test_a_reader_for_a_camera_the_model_lacks_fails_the_connect() -> None:
    await pace_session_create(ROBOT_API_URL)
    robot = Robot(MODEL_NAME, API_KEY, api_url=ROBOT_API_URL, local=ROBOT_LOCAL)
    robot.camera("elbow", lambda: _frame(0))
    with pytest.raises(UnknownCameraError, match='no camera "elbow"'):
        await robot.connect()
