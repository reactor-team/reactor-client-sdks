"""A generic `reactor_sdk.Reactor` and a `reactor_robot.Robot`, connected at
once in one process, each streaming media over its own transport.

The two packages call two native libraries, `libreactor_ffi` and
`libreactor_robot`, and each library links its own async runtime and its own
libwebrtc. Loading both (tests/test_two_libraries.py) does not show that two
copies of that transport state work side by side; this test does, with real
connections:

- the generic client publishes `webcam` to the echo model (integration-tests/
  echo, `REACTOR_API_URL`) and receives `main_video` frames of the colour it
  pushes;
- the robot streams captures to robot-echo (`REACTOR_ROBOT_API_URL`) and
  receives actions that carry back the stamps of captures it sent;

both at the same time, after which both close.

Needs the echo runtime as well as robot-echo's: in local mode,
`mise run integration:runtime:start` starts it on 18080 beside
`ROBOT_RUNTIMES`. reactor-sdk comes from this checkout through the dev group.
"""

from __future__ import annotations

import asyncio
import os

import numpy as np
from conftest import (
    API_KEY,
    API_URL,
    LOCAL,
    ROBOT_API_URL,
    ROBOT_LOCAL,
    pace_session_create,
    wait_until,
)
from reactor_sdk import ConflictError, Reactor
from reactor_sdk import _ffi as generic_ffi

from reactor_robot import Actions, Robot
from reactor_robot import _ffi as robot_ffi

GENERIC_MODEL = os.environ.get("REACTOR_MODEL_NAME", "reactor/echo")
ROBOT_MODEL = os.environ.get("REACTOR_ROBOT_MODEL_NAME", "reactor/robot-echo")
CAMERA = "scene"
WIDTH, HEIGHT = 64, 48
HZ = 30
COLOUR = (200, 40, 90)
# How far, per channel, a lossy video round trip may move a solid frame's mean.
CODEC_TOLERANCE = 30
WANTED_FRAMES = 10
WANTED_ACTIONS = 10
TIMEOUT_S = 60.0
# How long a local connect waits for the echo runtime to free up.
LOCAL_BUSY_TIMEOUT_S = 30.0


async def _connect_generic(client: Reactor) -> None:
    """`client.connect()`, waiting out a local runtime still closing the
    session before, as sdks/python/integration-tests' `paced_connect` does."""
    await pace_session_create(API_URL if LOCAL else None)
    deadline = asyncio.get_running_loop().time() + LOCAL_BUSY_TIMEOUT_S
    while True:
        try:
            await client.connect()
            return
        except ConflictError:
            if not LOCAL or asyncio.get_running_loop().time() > deadline:
                raise
            await asyncio.sleep(0.5)


async def test_a_generic_client_and_a_robot_stream_media_at_once_in_one_process() -> None:
    # Two libraries, not one: the packages are not sharing a copy.
    assert generic_ffi._find_lib() != robot_ffi._find_robot_lib()

    generic = Reactor(model_name=GENERIC_MODEL, api_key=API_KEY, api_url=API_URL, local=LOCAL)
    robot: Robot | None = None
    frames: list[np.ndarray] = []
    actions: list[Actions] = []
    sent_stamps: set[int] = set()
    try:
        await _connect_generic(generic)
        webcam = await generic.publish_track("webcam")
        generic.track("main_video").on_frame(lambda frame: frames.append(frame))

        await pace_session_create(ROBOT_API_URL)
        robot = await Robot(
            ROBOT_MODEL, API_KEY, api_url=ROBOT_API_URL, local=ROBOT_LOCAL, cameras=[CAMERA]
        ).connect()
        robot.on_actions(actions.append)

        pushed = np.empty((HEIGHT, WIDTH, 3), dtype=np.uint8)
        pushed[:, :] = COLOUR
        captured = bytes(COLOUR) * (WIDTH * HEIGHT)

        async def stream() -> None:
            seq = 0
            while True:
                webcam.push_frame(pushed)
                with robot.capture() as cap:
                    cap.frame(CAMERA, captured, width=WIDTH, height=HEIGHT)
                    cap.state({"seq": seq})
                    sent_stamps.add(cap.capture_time_us)
                    robot.send(cap)
                seq += 1
                await asyncio.sleep(1 / HZ)

        streamer = asyncio.create_task(stream())
        try:
            await wait_until(
                lambda: (
                    (len(frames) >= WANTED_FRAMES and len(actions) >= WANTED_ACTIONS)
                    or streamer.done()
                ),
                timeout=TIMEOUT_S,
            )
            if streamer.done():
                streamer.result()  # what stopped the stream
        finally:
            streamer.cancel()
            await asyncio.gather(streamer, return_exceptions=True)

        # Both transports were up at once, each with its media flowing.
        assert generic.status == "ready"
        assert robot.session_id is not None
    finally:
        if robot is not None:
            robot.on_actions(None)
            await asyncio.to_thread(robot.close)
        try:
            await generic.disconnect()
        finally:
            generic.close()

    assert len(frames) >= WANTED_FRAMES, f"{len(frames)} main_video frames arrived"
    mean = frames[-1].reshape(-1, 3).mean(axis=0)
    assert all(abs(got - want) <= CODEC_TOLERANCE for got, want in zip(mean, COLOUR)), (
        f"main_video's mean colour {tuple(mean.round(1))} is not the pushed {COLOUR}"
    )
    assert len(actions) >= WANTED_ACTIONS, f"{len(actions)} actions arrived"
    for answered in actions:
        assert answered.capture_time_us in sent_stamps, (
            f"step {answered.step}: {answered.capture_time_us} is not the stamp of a capture sent"
        )
