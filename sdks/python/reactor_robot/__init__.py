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

Built on libreactor_ffi, shipped in the ``reactor-sdk`` wheel.
"""

from ._robot import (
    Actions,
    Capture,
    InvalidArgumentError,
    NotConnectedError,
    Robot,
    RobotError,
    UnknownCameraError,
    now_us,
)

__all__ = [
    "Robot",
    "Capture",
    "Actions",
    "now_us",
    "RobotError",
    "InvalidArgumentError",
    "NotConnectedError",
    "UnknownCameraError",
]
