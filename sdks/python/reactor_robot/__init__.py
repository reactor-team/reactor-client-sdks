"""
Reactor Robot SDK — a robot that streams what it observes to a policy model and
receives the actions it computes.

Every observation is a capture with one stamp, read once from the robot's
clock; the model pairs frames and state by it, and every `Actions` names the
stamp of the capture it answers. Example::

    from reactor_robot import Robot

    robot = Robot.connect("my-policy", api_key="...")
    robot.on_actions(lambda a: print(a.step, a.capture_time_us, a.chunk[0]))
    try:
        while True:
            with robot.capture() as cap:
                cap.frame("scene", camera.read())  # (height, width, 3) uint8
                cap.state({"joints": arm.joints()})
                robot.send(cap)
            robot.dispatch(timeout=0.05)
    finally:
        robot.close()

Each attempt at a task runs as an episode; leaving the block on an exception
ends it as aborted, and no chunk of another episode reaches the callback::

    with robot.episode(task="pick the cube", seed=7) as ep:
        ...

For an evaluation, `run_episodes` runs a number of episodes in a row, each
until the model, an operator or its own step limit ends it, and returns how
each turned out::

    results = robot.run_episodes("pick the cube", 10, reset_scene, max_steps=200)

An `Operator` joins the session a robot started and watches what the model
shows: a camera by its name, which resumes the camera's view
(``<camera>_view``), or any other output. Everything else stays paused::

    from reactor_robot import Operator

    op = Operator.connect(session_id, token)
    op.watch(["scene"])
    async for a in op.actions():  # each step's actions, joined to its frames
        print(a.step, a.frames.get("scene"), a.missing)

Built on libreactor_ffi, shipped in the ``reactor-sdk`` wheel.
"""

from ._operator import Operator, OperatorActions, ViewFrame
from ._robot import (
    Actions,
    Capture,
    Episode,
    EpisodeScope,
    EpisodeSummary,
    InvalidArgumentError,
    MediaReceived,
    NotConnectedError,
    Robot,
    RobotError,
    UnknownCameraError,
    UnknownTrackError,
    now_us,
)

__all__ = [
    "Robot",
    "Operator",
    "OperatorActions",
    "ViewFrame",
    "Capture",
    "Actions",
    "Episode",
    "EpisodeSummary",
    "EpisodeScope",
    "MediaReceived",
    "now_us",
    "RobotError",
    "InvalidArgumentError",
    "NotConnectedError",
    "UnknownCameraError",
    "UnknownTrackError",
]
