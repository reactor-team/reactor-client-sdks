"""
Reactor Robot SDK — a robot that streams what it observes to a policy model and
receives the actions it computes. Experimental.

Experimental: the robot SDK and the policy models it talks to, built on
reactor-runtime's ``ReactorRobotApp``, may change in a minor release.

Every observation is a capture with one stamp, read once from the robot's
clock; the model pairs frames and state by it, and every `Actions` names the
stamp of the capture it answers. Example::

    from reactor_robot import Robot

    with Robot("my-policy", api_key="...") as robot:
        robot.on_actions(lambda a: print(a.step, a.capture_time_us, a.chunk[0]))
        while True:
            with robot.capture() as cap:
                cap.frame("scene", camera.read())  # (height, width, 3) uint8
                cap.state({"joints": arm.joints()})
                robot.send(cap)
            robot.dispatch(timeout=0.05)

Or let the SDK run the loop: register what to read, as calls or decorators,
and `run` ticks at a fixed rate, one stamp per tick, reading every camera and
the state in parallel, until Ctrl-C::

    robot = Robot("my-policy", api_key="...", hz=30)

    @robot.camera("scene")
    def scene():
        return camera.read()

    @robot.state
    def state():
        return {"joints": arm.joints()}

    robot.on_actions(play)
    robot.set(task_description="pick the cube")  # set at every connect
    robot.run()

    # or all in one call
    Robot("my-policy", hz=30, cameras={"scene": camera.read}, state=state,
          on_actions=play).run()

`send` returns a future of that capture's actions, or of None when a stepped
model had none to send, and `send_observation` does a capture and its send in
one call::

    actions = robot.send_observation({"scene": image}, {"joints": q}).result(timeout=1)

A call that goes over the network returns a `RobotFuture`, awaited from async
code or blocked on with ``result(timeout)``, and cancelled with ``cancel()``;
no call has a blocking and an async twin. `Robot.connect` is one, and tries
again until the session is ready::

    robot = await Robot("my-policy", api_key="...").connect()
    robot = Robot("my-policy", api_key="...").connect().result(timeout=30)

Each attempt at a task runs as an episode; leaving the block on an exception
ends it as aborted, and no chunk of another episode reaches the callback::

    with robot.episode(task="pick the cube", seed=7) as ep:
        ...

For an evaluation, `run_episodes` runs a number of episodes in a row, each
until the model, an operator or its own step limit ends it, and returns how
each turned out::

    results = robot.run_episodes("pick the cube", 10, reset_scene, max_steps=200).result()

An `Operator` joins the session a robot started and watches what the model
shows: a camera by its name, which resumes the camera's view
(``<camera>_view``), or any other output. Everything else stays paused::

    from reactor_robot import Operator

    op = Operator.connect(session_id, token)
    op.watch(["scene"])
    async for a in op.actions():  # each step's actions, joined to its frames
        print(a.step, a.frames.get("scene"), a.missing)

Another client joins as any role the model declares that does not step the
policy, with `Participant`; the role is required, and `send_command` sends
only the commands the model's ``joined`` lists for it::

    from reactor_robot import Participant

    viewer = Participant.connect(session_id, token, role="viewer")
    viewer.watch(["scene"])
    viewer.on_actions(lambda a: print(a.step, sorted(a.frames)))
    print(viewer.commands)

`Robot` and `Operator` take a ``role`` too, ``robot`` and ``operator`` by
default; a robot's role must step the policy, and an operator's must not.

An operator may also start an episode and end the one running with how it
turned out; the robot sees that end as any other. `episodes()` hands over each
episode with its actions::

    op.start_episode(task="pick the cube")
    async for ep in op.episodes():
        async for a in ep:  # the actions of this episode, until it ends
            if done(a):
                await asyncio.to_thread(op.end_episode, result="success")
        print(ep.episode.id, ep.ended.result)

A model that saves step results keeps what each step did for 300 s: read an
episode's steps with ``ep.steps()``, and copy them to a directory with
``ep.record(path)``, which ``reactor-robot export`` turns into a LeRobot
dataset or an MCAP file::

    with robot.episode(task="pick the cube") as ep:
        ...
    for step in ep.steps().result():
        print(step.step, step.capture_time_us, step.chunk)
    ep.record("episodes/0001").result()

Have the SDK play each chunk on the robot's clock with `execute`, hear why
the robot holds with `on_hold`, and follow its connection, which it gets back
on its own after a loss, with `on_connection`::

    @robot.execute
    def play(row):
        arm.command(row.values)

    robot.on_hold(lambda hold: arm.stop())
    robot.on_connection(lambda event: print(event.state, event.attempt))

Built on libreactor_robot, shipped in the ``reactor-robot-sdk`` wheel. Also
importable as ``reactor_sdk.robot`` with ``pip install reactor-sdk[robot]``.
"""

from importlib.metadata import PackageNotFoundError
from importlib.metadata import version as _version

from ._actions import ActionRow, Actions
from ._auth import DEFAULT_API_URL, LOCAL_API_URL, AuthError, fetch_jwt
from ._capture import Capture
from ._errors import (
    CaptureFailedError,
    CaptureOtherEpisodeError,
    CaptureSkippedError,
    CommandNotAllowedError,
    InvalidArgumentError,
    NotConnectedError,
    RobotClosedError,
    RobotError,
    UnknownCameraError,
    UnknownTrackError,
)
from ._future import RobotFuture
from ._operator import Operator, OperatorActions, OperatorEpisode, Participant, ViewFrame
from ._robot import (
    ConnectionEvent,
    Episode,
    EpisodeEnded,
    EpisodeRecording,
    EpisodeScope,
    EpisodeStep,
    EpisodeSummary,
    Hold,
    MediaReceived,
    ReaderStats,
    Robot,
    RunStats,
    StepFile,
    now_us,
)

try:
    __version__ = _version("reactor-robot-sdk")
except PackageNotFoundError:  # a checkout without an install
    __version__ = "0.0.0"

__all__ = [
    "__version__",
    "Robot",
    "RobotFuture",
    "Participant",
    "Operator",
    "OperatorActions",
    "OperatorEpisode",
    "ViewFrame",
    "Capture",
    "Actions",
    "ActionRow",
    "Hold",
    "ConnectionEvent",
    "Episode",
    "EpisodeEnded",
    "EpisodeSummary",
    "EpisodeScope",
    "EpisodeStep",
    "EpisodeRecording",
    "StepFile",
    "MediaReceived",
    "RunStats",
    "ReaderStats",
    "now_us",
    "RobotError",
    "RobotClosedError",
    "CaptureSkippedError",
    "CaptureFailedError",
    "CaptureOtherEpisodeError",
    "CommandNotAllowedError",
    "InvalidArgumentError",
    "NotConnectedError",
    "UnknownCameraError",
    "UnknownTrackError",
    "AuthError",
    "fetch_jwt",
    "DEFAULT_API_URL",
    "LOCAL_API_URL",
]
