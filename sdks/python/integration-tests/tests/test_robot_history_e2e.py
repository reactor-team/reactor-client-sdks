"""A stepped robot fills the model's history window with the frames nearest its instants.

`reactor_sdk.robot.Robot(mode="stepped")` end to end — real `libreactor_ffi`, real
WebRTC — against the `history` variant of the reference robot policy. CI runs
it against a local runtime serving `integration-tests/robot-echo` with
`ROBOT_ECHO_VARIANT=history` (`REACTOR_ROBOT_HISTORY_API_URL`); pointed at a
platform instead, the model is `reactor/robot-echo-history` unless
`REACTOR_ROBOT_HISTORY_MODEL_NAME` names another.

The model's observation holds a window of `HISTORY` instants, `PERIOD_US`
apart and counted back from the capture's stamp, each the frame stamped
nearest it, the older of two equally near. The robot learns the window from
the model's `joined` answer; an instant before the session's first frame
holds that frame, which is also the capture sent nearest it. A step takes
longer than the window spans, and the robot captures faster than that, so
between two steps the robot replaces several captures in its slot. It keeps
their frames and sends, with the next request, those nearest the instants
since the last request. Every instant of a window then falls after the step
before it, so each holds the frame of the capture sent nearest it: a robot
that sent only each request's own capture would leave those instants the
frames of the requests on either side.

Each capture's frame is one solid colour that names it (`_colour`). The
model echoes, per instant of its window, the mean of each colour channel of
the frame it holds there, and the test reads back which capture that is.
"""

from __future__ import annotations

import asyncio
import os
from typing import Any

from conftest import API_KEY, ROBOT_HISTORY_API_URL, ROBOT_LOCAL, pace_session_create, wait_until

from reactor_sdk.robot import Actions, Robot

MODEL_NAME = os.environ.get("REACTOR_ROBOT_HISTORY_MODEL_NAME", "reactor/robot-echo-history")
CAMERA = "scene"
WIDTH, HEIGHT = 64, 48
HZ = 30
# The model's window: integration-tests/robot-echo's HISTORY and HISTORY_FPS.
HISTORY = 3
PERIOD_US = 1_000_000 // 10
WANTED_ACTIONS = 6
TIMEOUT_S = 60.0
# Each channel takes 16 levels, 16 apart, so a lossy codec cannot move a
# frame's colour to another capture's: 256 captures, then the names repeat.
LEVELS = 16


def _colour(seq: int) -> tuple[int, int, int]:
    """The solid colour of capture `seq`'s frame."""
    low, high = seq % LEVELS, (seq // LEVELS) % LEVELS
    return (low * 16 + 8, high * 16 + 8, 128)


def _seq_of(channels: list[float]) -> int:
    """The capture, modulo `LEVELS ** 2`, whose colour has these channel means."""
    low = min(LEVELS - 1, max(0, round((channels[0] - 8) / 16)))
    high = min(LEVELS - 1, max(0, round((channels[1] - 8) / 16)))
    return low + LEVELS * high


def _nearest(sent: list[tuple[int, int]], instant_us: int, until_us: int) -> int:
    """The capture sent nearest `instant_us` among those stamped by `until_us`,
    the older of two equally near."""
    candidates = [(abs(stamp - instant_us), stamp, seq) for stamp, seq in sent if stamp <= until_us]
    return min(candidates)[2]


async def test_a_stepped_window_holds_the_frame_nearest_each_instant() -> None:
    await pace_session_create(ROBOT_HISTORY_API_URL)
    robot = await Robot(
        MODEL_NAME,
        API_KEY,
        api_url=ROBOT_HISTORY_API_URL,
        local=ROBOT_LOCAL,
        mode="stepped",
        cameras=[CAMERA],
    ).connect()
    sent: list[tuple[int, int]] = []
    received: list[Actions] = []
    robot.on_actions(received.append)
    try:

        async def stream() -> None:
            seq = 0
            while True:
                with robot.capture() as cap:
                    cap.frame(
                        CAMERA, bytes(_colour(seq)) * (WIDTH * HEIGHT), width=WIDTH, height=HEIGHT
                    )
                    cap.state({"seq": seq})
                    sent.append((cap.capture_time_us, seq))
                    robot.send(cap)
                seq += 1
                await asyncio.sleep(1 / HZ)

        streamer = asyncio.create_task(stream())
        try:
            await wait_until(
                lambda: len(received) >= WANTED_ACTIONS or streamer.done(), timeout=TIMEOUT_S
            )
            if streamer.done():
                streamer.result()
        finally:
            streamer.cancel()
            await asyncio.gather(streamer, return_exceptions=True)
    finally:
        robot.on_actions(None)
        await asyncio.to_thread(robot.close)

    assert len(received) >= WANTED_ACTIONS
    for actions in received:
        window: Any = actions.extra.get("window")
        assert isinstance(window, list) and len(window) == HISTORY, (
            f"step {actions.step}: the model's window is {window!r}, not {HISTORY} instants"
        )
        stamp = actions.capture_time_us
        got = [_seq_of(channels) for channels in window]
        expected = [
            _nearest(sent, stamp - (HISTORY - 1 - i) * PERIOD_US, stamp) % LEVELS**2
            for i in range(HISTORY)
        ]
        assert got == expected, (
            f"step {actions.step} at {stamp}: the window holds captures {got}, "
            f"the captures sent nearest its instants are {expected}; "
            f"sent {[(st, sq) for st, sq in sent if stamp - HISTORY * PERIOD_US <= st <= stamp]}"
        )
