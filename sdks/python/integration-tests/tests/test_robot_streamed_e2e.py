"""A Python robot streams one camera and its state, and gets actions back.

`reactor_robot.Robot` end to end — real `libreactor_ffi`, real WebRTC — against
the reference robot policy, `reactor/robot-echo` by default (override with
`REACTOR_ROBOT_MODEL_NAME`), in a streamed session. Each capture carries one
frame of the `scene` camera and a state, both under the capture's one stamp:
the frame travels as video with the stamp beside it, the state as an
`observe` message. The model joins the two by that stamp and answers each step
with `actions` carrying it back.

What the reference model returns, and this test reads, is in each action's
`extra`: `skew_us`, the stamp of each camera's frame minus the observation's
stamp, and `state`, the state of the observation as the model received it.
So, per action:

- `capture_time_us` is the stamp of a capture this robot sent: the stamp made
  the whole trip, robot clock to model and back, unchanged;
- `skew_us` is zero for `scene`: the frame and the state the model paired came
  from the same capture;
- `state` is the state sent with that capture: the pairing is the right one,
  not merely two parts that happen to share a stamp;
- `rgb`, the mean colour of the `scene` frame the model observed, is the
  colour this robot drew for that capture (`_frame`), within what the video
  codec moves it: the model saw the pixels of the capture it answered, not
  only its stamp.

Frames dropped along the way are expected (the robot's encoder queue, the
model skipping captures it was too slow for), so the test asks for a number of
actions, not one per capture.
"""

from __future__ import annotations

import asyncio
import os
from typing import Any

from conftest import (
    API_KEY,
    LOCAL,
    ROBOT_API_URL,
    needs_robot_join,
    pace_session_create,
    wait_until,
)

from reactor_robot import Actions, Robot

pytestmark = needs_robot_join

MODEL_NAME = os.environ.get("REACTOR_ROBOT_MODEL_NAME", "reactor/robot-echo")
CAMERA = "scene"
WIDTH, HEIGHT = 64, 48
HZ = 30
# Enough steps that a pairing or stamp bug cannot pass by luck, few enough to
# arrive in seconds at the model's pace.
WANTED_ACTIONS = 10
# How far, per colour channel, the video codec may move a solid frame's mean:
# under half the 16 between two captures' colours, so a neighbour's fails.
CODEC_TOLERANCE = 6
TIMEOUT_S = 60.0


def _colour(seq: int) -> tuple[int, int, int]:
    """The solid colour of capture `seq`'s frame: 16 levels, 16 apart, on each
    of two channels, so two captures under 256 apart never share it and two
    neighbours differ by 16 on at least one channel."""
    return ((seq % 16) * 16 + 8, ((seq // 16) % 16) * 16 + 8, 128)


def _frame(seq: int) -> bytes:
    """A solid RGB8 frame whose colour changes with `seq`."""
    return bytes(_colour(seq)) * (WIDTH * HEIGHT)


async def test_actions_carry_the_stamp_of_a_capture_sent_with_zero_skew() -> None:
    await pace_session_create(ROBOT_API_URL)
    robot = await asyncio.to_thread(
        Robot.connect,
        MODEL_NAME,
        API_KEY,
        api_url=ROBOT_API_URL,
        local=LOCAL,
        cameras=[CAMERA],
    )
    sent: dict[int, dict[str, Any]] = {}
    received: list[Actions] = []
    # Set with this loop running, so every callback runs on it, in order.
    robot.on_actions(received.append)
    try:

        async def stream() -> None:
            seq = 0
            while True:
                with robot.capture() as cap:
                    state = {"seq": seq, "joints": [seq * 0.1, -seq * 0.1]}
                    cap.frame(CAMERA, _frame(seq), width=WIDTH, height=HEIGHT)
                    cap.state(state)
                    sent[cap.capture_time_us] = state
                    robot.send(cap)
                seq += 1
                await asyncio.sleep(1 / HZ)

        streamer = asyncio.create_task(stream())
        try:
            await wait_until(
                lambda: len(received) >= WANTED_ACTIONS or streamer.done(), timeout=TIMEOUT_S
            )
            if streamer.done():
                streamer.result()  # what stopped the stream: a send that failed
        finally:
            streamer.cancel()
            await asyncio.gather(streamer, return_exceptions=True)
    finally:
        robot.on_actions(None)
        await asyncio.to_thread(robot.close)

    assert len(received) >= WANTED_ACTIONS
    steps = [a.step for a in received]
    assert steps == sorted(steps) and len(set(steps)) == len(steps), steps
    stamps = [a.capture_time_us for a in received]
    assert stamps == sorted(stamps) and len(set(stamps)) == len(stamps), stamps
    for actions in received:
        assert actions.capture_time_us in sent, (
            f"step {actions.step}: {actions.capture_time_us} is not the stamp of a capture sent"
        )
        assert actions.extra.get("skew_us") == {CAMERA: 0}, (
            f"step {actions.step}: frame and state paired with skew {actions.extra.get('skew_us')}"
        )
        assert actions.extra.get("state") == sent[actions.capture_time_us], (
            f"step {actions.step}: the model paired the frame with another capture's state"
        )
        drawn = _colour(sent[actions.capture_time_us]["seq"])
        seen = actions.extra.get("rgb", {}).get(CAMERA)
        assert seen is not None and all(
            abs(got - want) <= CODEC_TOLERANCE for got, want in zip(seen, drawn, strict=True)
        ), f"step {actions.step}: the model saw colour {seen}, the capture was drawn {drawn}"
