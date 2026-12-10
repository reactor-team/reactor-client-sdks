"""An operator watches the camera a robot streams, and gets each step's
actions joined to the frame the step observed.

`reactor_robot.Robot` and `reactor_robot.Operator` end to end — real
`libreactor_ffi`, real WebRTC — against the reference robot policy,
`reactor/robot-echo` by default (override with `REACTOR_ROBOT_MODEL_NAME`), in
a streamed session. The model must show its `scene` camera on a view,
`scene_view`, and send with each `actions` the stamps of the view frames it
emitted, so the operator can tell which frame shows which capture.

The robot streams captures of `scene` plus a state. The operator joins the
robot's session by its id, watches `scene` (which resumes `scene_view` on the
operator's connection only), and reads `Operator.actions()`. Per action:

- a frame in `a.frames["scene"]` was already in the operator's hands when the
  actions arrived, since the join looks it up among the frames received so
  far: the camera reached the operator before the actions did;
- that frame carries the actions' `capture_time_us`, the stamp of a capture
  the robot sent: it is the frame the step observed;
- a step with no such frame names `scene` in `a.missing` instead, and most
  steps have their frame.

And the robot, which resumed nothing, received no media at all, even with the
operator watching the view of its camera.

The first steps after `watch` may miss their frame while the view's stream
starts, and frames may be dropped along the way, so the test asks for a
majority, not for every step.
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

from reactor_robot import MediaReceived, Operator, OperatorActions, Robot
from reactor_sdk._auth import fetch_jwt

pytestmark = needs_robot_join

MODEL_NAME = os.environ.get("REACTOR_ROBOT_MODEL_NAME", "reactor/robot-echo")
CAMERA = "scene"
WIDTH, HEIGHT = 64, 48
HZ = 30
# Enough steps that "most" means something, few enough to arrive in seconds.
WANTED_ACTIONS = 30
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
    return fetch_jwt(API_KEY, ROBOT_API_URL, sessions=[session_id])


async def test_the_operator_gets_each_step_joined_to_the_frame_it_observed() -> None:
    await pace_session_create(ROBOT_API_URL)
    robot = await asyncio.to_thread(
        Robot.connect,
        MODEL_NAME,
        API_KEY,
        api_url=ROBOT_API_URL,
        local=LOCAL,
        cameras=[CAMERA],
    )
    operator: Operator | None = None
    sent: dict[int, dict[str, Any]] = {}
    received: list[OperatorActions] = []
    try:

        async def stream() -> None:
            seq = 0
            while True:
                with robot.capture() as cap:
                    state = {"seq": seq}
                    cap.frame(CAMERA, _frame(seq), width=WIDTH, height=HEIGHT)
                    cap.state(state)
                    sent[cap.capture_time_us] = state
                    robot.send(cap)
                seq += 1
                await asyncio.sleep(1 / HZ)

        streamer = asyncio.create_task(stream())
        try:
            session_id = robot.session_id
            assert session_id, "a connected robot has a session"
            token = await asyncio.to_thread(_operator_token, session_id)
            operator = await asyncio.to_thread(
                Operator.connect, session_id, token, api_url=ROBOT_API_URL, local=LOCAL
            )
            actions = operator.actions(maxsize=WANTED_ACTIONS * 2)
            watched = await asyncio.to_thread(operator.watch, [CAMERA])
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

            # Read while the operator still watches the robot's camera.
            media = robot.media_received
        finally:
            streamer.cancel()
            await asyncio.gather(streamer, return_exceptions=True)
    finally:
        if operator is not None:
            await asyncio.to_thread(operator.close)
        await asyncio.to_thread(robot.close)

    assert media == MediaReceived(video_frames=0, audio_frames=0), (
        f"the robot resumed nothing, yet received {media}"
    )
    assert len(received) >= WANTED_ACTIONS
    steps = [a.step for a in received]
    assert steps == sorted(steps) and len(set(steps)) == len(steps), steps

    joined = 0
    for a in received:
        assert a.capture_time_us in sent, (
            f"step {a.step}: {a.capture_time_us} is not the stamp of a capture sent"
        )
        frame = a.frames.get(CAMERA)
        if frame is None:
            assert a.missing == (CAMERA,), (
                f"step {a.step}: no frame of {CAMERA!r}, yet missing is {a.missing}"
            )
            continue
        assert a.missing == (), f"step {a.step}: {a.missing} missing alongside its frame"
        assert frame.capture_time_us == a.capture_time_us, (
            f"step {a.step}: joined to the frame of {frame.capture_time_us}, "
            f"not of {a.capture_time_us}"
        )
        assert len(frame.data) == frame.width * frame.height * 4  # BGRA
        joined += 1
    assert joined * 2 > len(received), (
        f"only {joined} of {len(received)} steps were joined to their frame"
    )
