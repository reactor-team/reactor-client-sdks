"""Robot echo for the robot SDK's integration suite.

A robot policy that answers every observation with what it observed, so a
test can check stamps and pairing end to end: each action's ``extra`` holds
``skew_us``, the stamp of each camera's frame minus the observation's stamp,
``state``, the state the policy paired with those frames, and ``rgb``, the
mean of each colour channel of each camera's frame, for a test to tell which
capture's pixels the policy saw. Its chunk is one row, the step number.

``ROBOT_ECHO_VARIANT`` picks what the runtime serves, as the suites need it:

- ``streamed`` (the default): one camera, ``scene``, shown on ``scene_view``;
  each observation starts an episode on its own when none runs, so a robot
  that never starts one still gets its actions. Streamed and stepped
  sessions alike.
- ``cameras``: three cameras, ``scene``, ``wrist_left`` and ``wrist_right``; a
  camera late by more than ``LATE_DEADLINE_MS`` gets its last frame repeated.
  For the replay test, which delays and drops cameras.
- ``episodes``: one camera, ``scene``; the policy runs only inside an episode
  a client starts with ``start_episode``, and each step result keeps what the
  policy observed (``save_observations``).
- ``history``: one camera, ``scene``; each observation holds a window of
  ``HISTORY`` instants ``1 / HISTORY_FPS`` apart, and each step takes
  ``HISTORY_GENERATE_S``, longer than the window, so every instant of a
  window falls after the step before it. The instants before the session's
  first frame hold that frame (``history_fill="pad_oldest"``, the default):
  a ``"wait"`` would refuse the first steps at once, and the instants of the
  step after one of those fall before it. Each action's ``extra``
  also holds ``window``: per instant, oldest first, the mean of each colour
  channel of the frame the model holds there, for a test to tell which
  capture's frame it is. Streamed and stepped sessions.
- ``executed``: one camera, ``scene``; the policy waits for the robot's
  ``executed`` report of each chunk before its next step (``trigger =
  "executed"``), for the test of a robot that plays its chunks itself.

Every variant declares a third role beside ``robot`` and ``operator``:
``viewer``, which does not step, for a client that joins with a role of the
model's own.

In every variant, a state with ``no_actions`` set gets no actions: the step
works and answers nothing, as a policy with nothing new to play.

The runtime saves every step's result (``reactor.yaml``'s
``runtime.step_results``), for a robot to read back.
"""

from __future__ import annotations

import os
import time
from collections.abc import Mapping, Sequence
from pathlib import Path
from typing import Any

from reactor_runtime import MediaInput, Video
from reactor_runtime.apps.robot import Actions, Observation, ReactorRobotApp, Role

VARIANT = os.environ.get("ROBOT_ECHO_VARIANT", "streamed")
VARIANTS = ("streamed", "cameras", "episodes", "history", "executed")
if VARIANT not in VARIANTS:
    raise ValueError(f"ROBOT_ECHO_VARIANT must be one of {VARIANTS}, not {VARIANT!r}")

# How long a capture waits for a late camera before it repeats the camera's
# last frame, in the "cameras" variant: well under the replay test's delay.
LATE_DEADLINE_MS = 100

# The "history" variant's window: HISTORY instants, 1 / HISTORY_FPS apart, and
# a step longer than the window, so all of a window's instants come after the
# step before it.
HISTORY = 3
HISTORY_FPS = 10
HISTORY_GENERATE_S = 0.3

if VARIANT == "cameras":

    class Cameras(MediaInput):
        scene: Video
        wrist_left: Video
        wrist_right: Video

else:

    class Cameras(MediaInput):  # type: ignore[no-redef]
        scene: Video


def _plain(value: Any) -> Any:
    """`value` as plain JSON: the observation's state comes frozen, its
    objects as read-only mappings and its arrays as tuples."""
    if isinstance(value, Mapping):
        return {str(k): _plain(v) for k, v in value.items()}
    if isinstance(value, Sequence) and not isinstance(value, str | bytes):
        return [_plain(v) for v in value]
    return value


class RobotEcho(ReactorRobotApp):
    """Answers each observation with its skews and its state."""

    media: Cameras
    # A connection that never joins plays the robot, so a client that sends
    # no join (the robot SDK before it took a role) still steps the policy.
    default_role = "robot"
    # The two default roles, plus ``viewer``, a role of the policy's own that
    # does not step, for the robot SDK's Participant test: it may send every
    # command but those only a role that steps may send (``observe``, ...).
    roles = {"robot": Role(step=True), "operator": Role(), "viewer": Role()}
    episodes = "explicit" if VARIANT == "episodes" else "implicit"
    save_observations = VARIANT == "episodes"
    if VARIANT == "cameras":
        sync_deadline_ms = LATE_DEADLINE_MS
        on_late = "repeat_last"
    if VARIANT == "history":
        fps = HISTORY_FPS
        history = HISTORY
    if VARIANT == "executed":
        trigger = "executed"

    def load(self, config_path: Path | None) -> None:
        """Nothing to load: the policy only echoes."""

    def generate(self, obs: Observation) -> Actions | None:
        if isinstance(obs.state, Mapping) and obs.state.get("no_actions"):
            return None
        # It answers at once, so its actions overtake the view frame of their
        # capture on the way to an operator, which holds them for it.
        if VARIANT == "history":
            time.sleep(HISTORY_GENERATE_S)
        extra: dict[str, Any] = {
            # The rows the robot reported it played of the chunk before, or
            # None when it reported none.
            "executed_rows": obs.executed_rows,
            "skew_us": _plain(obs.skew_us),
            "state": _plain(obs.state),
            # Per camera, each colour channel's mean over the frame observed;
            # a window's frames are in "window" instead.
            "rgb": {
                camera: [round(float(frame[..., c].mean()), 1) for c in range(3)]
                for camera, frame in obs.frames.items()
                if frame.ndim == 3
            },
        }
        if VARIANT == "history":
            # Per instant, oldest first: each colour channel's mean, which a
            # test reads back as the capture whose frame the instant holds.
            extra["window"] = [
                [round(float(frame[..., c].mean()), 1) for c in range(3)]
                for frame in obs.frames["scene"]
            ]
        return Actions(chunk=[[float(obs.step)]], dt_ms=20.0, extra=extra)
