"""One robot script, the same assertions, in streamed and in stepped mode.

`reactor_robot.Robot` end to end — real `libreactor_robot`, real WebRTC —
against the reference robot policy, which must run both streamed and stepped
sessions. CI runs it against a local runtime serving
`integration-tests/robot-echo` (`REACTOR_ROBOT_API_URL`, the runtime version
pinned in its `reactor.yaml`); pointed at a platform instead, the model is
`reactor/robot-echo` unless `REACTOR_ROBOT_MODEL_NAME` names another. The
script is written once and run with ``mode="streamed"`` and with
``mode="stepped"``; nothing else changes between the two runs.

How a capture reaches the model differs. Streamed, its frame travels as video
with the stamp beside it, its state as an `observe` message, and the model
joins the two by that stamp at its own pace. Stepped, the capture is one step
request carrying its frame and an `observe` call under its stamp, one step
runs at a time, and a capture sent while one runs waits in a slot of one,
replaced by a newer one. What comes back is the same `Actions`, so the same
checks hold for both, per action:

- `capture_time_us` is the stamp of a capture this robot sent, unchanged on
  its trip to the model and back;
- `skew_us`, in `extra`, is zero for `scene`: the frame and the state the
  model paired came from the same capture;
- `state`, in `extra`, is the state sent with that capture;
- the actions arrive in step order, each answering a newer capture than the
  last.

Captures go unanswered in both modes (the encoder queue or the model's pace
when streamed, the slot when stepped), so the test asks for a number of
actions, not one per capture.
"""

from __future__ import annotations

import asyncio
import os
from typing import Any, Literal

import pytest
from conftest import API_KEY, ROBOT_API_URL, ROBOT_LOCAL, pace_session_create, wait_until

from reactor_robot import Actions, Robot

MODEL_NAME = os.environ.get("REACTOR_ROBOT_MODEL_NAME", "reactor/robot-echo")
CAMERA = "scene"
WIDTH, HEIGHT = 64, 48
HZ = 30
# Enough steps that a pairing or stamp bug cannot pass by luck, few enough to
# arrive in seconds at the model's pace.
WANTED_ACTIONS = 10
TIMEOUT_S = 60.0


def _frame(seq: int) -> bytes:
    """A solid RGB8 frame whose colour changes with `seq`."""
    return bytes((seq % 256, (seq * 7) % 256, (seq * 13) % 256)) * (WIDTH * HEIGHT)


async def _drive(mode: Literal["streamed", "stepped"]) -> tuple[dict[int, Any], list[Actions]]:
    """Connect a robot in `mode`, send captures at `HZ` until `WANTED_ACTIONS`
    actions came back, and close it; returns the state sent under each stamp
    and the actions received, in order."""
    await pace_session_create(ROBOT_API_URL)
    robot = await Robot(
        MODEL_NAME, API_KEY, api_url=ROBOT_API_URL, local=ROBOT_LOCAL, mode=mode, cameras=[CAMERA]
    ).connect()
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
    return sent, received


@pytest.mark.parametrize("mode", ["streamed", "stepped"])
async def test_actions_answer_a_capture_sent_with_its_own_state_in_either_mode(
    mode: Literal["streamed", "stepped"],
) -> None:
    sent, received = await _drive(mode)

    assert len(received) >= WANTED_ACTIONS
    steps = [a.step for a in received]
    assert steps == sorted(steps) and len(set(steps)) == len(steps), steps
    stamps = [a.capture_time_us for a in received]
    assert stamps == sorted(stamps) and len(set(stamps)) == len(stamps), stamps
    for actions in received:
        assert actions.capture_time_us in sent, (
            f"{mode} step {actions.step}: {actions.capture_time_us} "
            "is not the stamp of a capture sent"
        )
        assert actions.extra.get("skew_us") == {CAMERA: 0}, (
            f"{mode} step {actions.step}: frame and state paired with skew "
            f"{actions.extra.get('skew_us')}"
        )
        assert actions.extra.get("state") == sent[actions.capture_time_us], (
            f"{mode} step {actions.step}: the model paired the frame with another capture's state"
        )


async def test_a_stepped_step_without_actions_gives_none_and_the_next_one_answers() -> None:
    await pace_session_create(ROBOT_API_URL)
    robot = await Robot(
        MODEL_NAME,
        API_KEY,
        api_url=ROBOT_API_URL,
        local=ROBOT_LOCAL,
        mode="stepped",
        cameras=[CAMERA],
    ).connect()
    try:

        async def step(state: dict[str, Any]) -> Actions | None:
            with robot.capture() as cap:
                cap.frame(CAMERA, _frame(1), width=WIDTH, height=HEIGHT)
                cap.state(state)
                return await asyncio.wait_for(robot.send(cap), TIMEOUT_S)

        assert await step({"no_actions": True}) is None
        answered = await step({"seq": 1})
        assert answered is not None and answered.extra["state"] == {"seq": 1}
    finally:
        await asyncio.to_thread(robot.close)
