"""The managed loop survives a lost connection: run, execute and on_hold.

`reactor_robot.Robot` with `run()`, `execute` and `on_hold` end to end — real
`libreactor_robot`, real WebRTC — against the variant of the reference robot
policy that waits for the robot to play each chunk before it steps again
(``trigger = "executed"``), `reactor/robot-echo-executed` by default
(override with `REACTOR_ROBOT_EXECUTED_MODEL_NAME`).

What the test needs from that model:

* one camera, `scene`, and the robot's state, as the reference policy has;
* a `task` field the robot sets (``set_task``), echoed in each action's
  ``extra["task"]``, so a test sees the field set again after a reconnect;
* in each action's ``extra["executed_rows"]``, the rows the robot reported
  playing of the step before (None when no report came in time);
* a command an operator may send, ``drop_robot_connection``, that closes the
  robot's connection on the runtime's side and keeps the session, as a
  network that drops does.

The robot runs at `HZ` and plays every chunk with `execute`. Once chunks flow
and the model hears the robot's executed reports, an `Operator` joins the
session and has the model close the robot's connection. The robot then holds
with ``disconnected``, reconnects on its own, joins, sets `task` and
publishes `scene` again, and the same run, never restarted, gets chunks again
that it plays and reports.
"""

from __future__ import annotations

import asyncio
import os
import threading
from typing import Any

import numpy as np
import pytest
from conftest import (
    API_KEY,
    API_URL,
    ROBOT_LOCAL,
    pace_session_create,
    wait_until,
)

from reactor_robot import (
    ActionRow,
    Actions,
    ConnectionEvent,
    Hold,
    Operator,
    Robot,
    RunStats,
    fetch_jwt,
)

MODEL_NAME = os.environ.get("REACTOR_ROBOT_EXECUTED_MODEL_NAME", "reactor/robot-echo-executed")
DROP_COMMAND = "drop_robot_connection"
CAMERA = "scene"
TASK = "stack the cubes"
WIDTH, HEIGHT = 64, 48
HZ = 20
#: Chunks to see on each side of the cut.
WANTED = 5


class Seen:
    """What the robot's callbacks saw, from whichever thread they ran on."""

    def __init__(self) -> None:
        self.lock = threading.Lock()
        self.actions: list[Actions] = []
        self.rows: list[ActionRow] = []
        self.holds: list[Hold] = []
        self.connection: list[ConnectionEvent] = []

    def add(self, kind: str, value: Any) -> None:
        with self.lock:
            getattr(self, kind).append(value)

    def count(self, kind: str) -> int:
        with self.lock:
            return len(getattr(self, kind))

    def states(self) -> list[str]:
        with self.lock:
            return [e.state for e in self.connection]


@pytest.mark.skipif(
    ROBOT_LOCAL,
    reason=(
        "a local runtime has no way for its model to close one client's connection, "
        "which drop_robot_connection needs; runs against a platform model"
    ),
)
async def test_run_execute_and_on_hold_survive_a_cut_connection() -> None:
    await pace_session_create()
    seen = Seen()
    tick = {"n": 0}

    def read_scene() -> Any:
        tick["n"] += 1
        return np.full((HEIGHT, WIDTH, 3), tick["n"] % 256, dtype=np.uint8)

    def read_state() -> dict[str, Any]:
        return {"seq": tick["n"], "joints": [0.0, 0.5]}

    robot = Robot(
        MODEL_NAME,
        API_KEY,
        api_url=API_URL,
        local=ROBOT_LOCAL,
        hz=HZ,
        cameras={CAMERA: read_scene},
        state=read_state,
        on_actions=lambda a: seen.add("actions", a),
        reconnect={"initial_ms": 100, "max_ms": 2_000, "max_attempts": 20},
    )
    robot.execute(lambda row: seen.add("rows", row))
    robot.on_hold(lambda hold: seen.add("holds", hold))
    robot.on_connection(lambda event: seen.add("connection", event))
    robot.set(task=TASK)

    runner = asyncio.create_task(asyncio.to_thread(robot.run))
    joiner = None
    try:
        # Chunks flow, are played, and the model hears the reports.
        await wait_until(lambda: seen.count("actions") >= WANTED, timeout=90)
        await wait_until(
            lambda: any(a.extra.get("executed_rows") for a in list(seen.actions)), timeout=30
        )
        await wait_until(lambda: seen.count("rows") > 0, timeout=10)
        session_id = robot.session_id
        assert session_id is not None

        # The model closes the robot's connection, as a network drop does.
        assert API_KEY is not None
        token = await asyncio.to_thread(fetch_jwt, API_KEY, API_URL, sessions=[session_id])
        joiner = await asyncio.to_thread(Operator.connect, session_id, token, api_url=API_URL)
        before = (seen.count("actions"), seen.count("rows"))
        await asyncio.to_thread(joiner.send_command, DROP_COMMAND, {})

        await wait_until(lambda: "reconnected" in seen.states(), timeout=90)
        await wait_until(lambda: seen.count("actions") >= before[0] + WANTED, timeout=60)
        await wait_until(lambda: seen.count("rows") > before[1], timeout=30)
        # The run never stopped.
        stats = robot.run_stats
        assert isinstance(stats, RunStats) and stats.running, stats
    finally:
        robot.stop()
        stats = await asyncio.wait_for(runner, timeout=30)
        if joiner is not None:
            joiner.close()

    assert isinstance(stats, RunStats) and not stats.running

    with seen.lock:
        states = [e.state for e in seen.connection]
        reasons = [h.reason for h in seen.holds]
        back = next(e for e in seen.connection if e.state == "reconnected")
        after = seen.actions[before[0] :]
        rows_after = seen.rows[before[1] :]

    # One loss: disconnected, then attempts, then back, and nothing failed.
    assert "failed" not in states, states
    lost = states.index("disconnected")
    assert states[lost + 1] == "reconnecting", states
    assert states.index("reconnected") > lost, states
    assert back.attempt >= 1 and back.session_id is not None
    # The robot held while it was away.
    assert "disconnected" in reasons, reasons

    # Back on the session, the robot joined and set its task again: the
    # chunks after the cut echo it.
    assert all(a.extra.get("task") == TASK for a in after), [a.extra for a in after]
    stamps = [a.capture_time_us for a in after]
    assert stamps == sorted(stamps), stamps
    # And it plays them, each row of a chunk in order, reported to the model.
    assert rows_after, "no row played after the reconnect"
    for chunk in {r.step for r in rows_after}:
        indices = [r.index for r in rows_after if r.step == chunk]
        assert indices == sorted(indices), indices
    assert any(a.extra.get("executed_rows") for a in after[1:]), [a.extra for a in after]
