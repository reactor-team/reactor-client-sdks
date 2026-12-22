# Robot SDK integration tests

`reactor_robot` — real `libreactor_robot`, real WebRTC — against local
reactor-runtimes serving the reference robot policy,
`integration-tests/robot-echo`, one runtime per variant. Nothing is mocked.
The unit suite (`mise run test:robot-python`) runs against a faked library;
this is where the whole path runs end to end.

## Running it

From the repo root, start one runtime per variant, and the echo runtime on
18080 (which `integration:runtime:start` starts by default) for
`test_two_libraries_e2e.py`, run the suite, and stop them:

```sh
ROBOT_RUNTIMES="streamed:18082 cameras:18083 episodes:18084 history:18085 executed:18086" \
  mise run integration:runtime:start
REACTOR_LOCAL=true \
  REACTOR_API_URL=http://localhost:18080 \
  REACTOR_ROBOT_API_URL=http://localhost:18082 \
  REACTOR_ROBOT_CAMERAS_API_URL=http://localhost:18083 \
  REACTOR_ROBOT_EPISODES_API_URL=http://localhost:18084 \
  REACTOR_ROBOT_HISTORY_API_URL=http://localhost:18085 \
  REACTOR_ROBOT_EXECUTED_API_URL=http://localhost:18086 \
  mise run test:robot-python:integration-tests
mise run integration:runtime:stop
```

The task builds `libreactor_robot`, `libreactor_ffi` and the `reactor-robot`
command-line tool first. To iterate on one test, build them once
(`cargo build -p reactor-robot-lib -p reactor-ffi --release` and
`cargo build -p reactor-robot-ffi --release --features export`), then, from
`sdks/robot/python`:

```sh
uv run --group dev pytest integration-tests/tests -v
```

Against a platform instead of local runtimes, leave `REACTOR_LOCAL` unset, set
`INTEGRATION_TESTS_REACTOR_API_KEY` and the `REACTOR_ROBOT_*_API_URL` /
`REACTOR_ROBOT_*_MODEL_NAME` variables; `REACTOR_ROBOT_LOCAL=true` keeps the
robot tests on local runtimes while the key is set, as the release workflow
does.

## What it tests

`test_two_libraries_e2e.py` connects a `reactor_sdk.Reactor` (the echo model,
`REACTOR_API_URL`) and a `reactor_robot.Robot` (robot-echo) at once, in one
process, and checks that frames flow on the first and actions on the second:
the two native libraries, each with its own runtime and libwebrtc, work side
by side. reactor-sdk comes from this checkout through the dev group.

`test_robot_streamed_e2e.py` drives `reactor_robot.Robot` instead, against
the reference robot policy, `reactor/robot-echo` by default; point it at
another with `REACTOR_ROBOT_MODEL_NAME`. Its module docstring says what it
expects the model to return. `test_operator_e2e.py` adds a
`reactor_robot.Operator` that joins the robot's session and watches its
camera's view, against the same model, which must show the camera on
`scene_view`.

`test_robot_modes_e2e.py` runs one robot script twice against the same
model, as `Robot(mode="streamed")` and as `Robot(mode="stepped")`, and checks
the same things both times: every action answers a capture sent, with that
capture's own state and zero skew on `scene`. The model must run stepped
sessions as well as streamed ones.

`test_robot_history_e2e.py` runs a stepped robot against a variant of the
reference policy whose observation holds a window of several instants,
`reactor/robot-echo-history` by default; point it at another with
`REACTOR_ROBOT_HISTORY_MODEL_NAME`. Its steps are slower than the window spans,
and each instant of the window must hold the frame of the capture sent nearest
it, which the model echoes by the frame's colour.

`test_robot_run_e2e.py` builds a `Robot` in one call, with a reader for `scene`
and one for the state, and has `run()` tick against the same model until enough
actions came back: each frame must pair with the state of its own tick.

`test_managed_loop_e2e.py` has `run()` tick, `execute` play every chunk and
`on_hold` listen while an `Operator` has the model close the robot's
connection, against a variant of the reference policy that waits for the
robot's `executed` report before each step, `reactor/robot-echo-executed` by
default; point it at another with `REACTOR_ROBOT_EXECUTED_MODEL_NAME`. The
model must echo the robot's `task` field and the rows it reported in each
action's `extra`, and offer an operator the `drop_robot_connection` command,
which closes the robot's connection and keeps the session. The robot must hold,
reconnect on its own, set `task` again, and play the chunks after the cut in the
same run.

`test_operator_episodes_e2e.py` has an operator end the episode a robot runs,
and start and end one of its own, against a variant of the reference policy
whose episodes a client starts, `reactor/robot-echo-episodes` by default; point
it at another with `REACTOR_ROBOT_EPISODES_MODEL_NAME`.

`test_episode_results_e2e.py` runs an episode, reads its steps back from the
model's step results, records them, and exports them with `reactor-robot
export` as a LeRobot dataset and as an MCAP file, against the same variant with
explicit episodes, which must save step results and its observations
(`save_observations`). The tool is built with its `export` feature: `cargo
build -p reactor-robot-ffi --release --features export`, or point
`REACTOR_ROBOT_CLI` at the binary.

`test_robot_replay_e2e.py` runs the `reactor-robot replay` command-line tool,
built from `reactor-robot-ffi` (`cargo build -p reactor-robot-ffi --release`, or point
`REACTOR_ROBOT_CLI` at the binary). It replays a recording of three cameras,
`scene`, `wrist_left` and `wrist_right`, plus a state, with a late camera, lost
frames, a cut link and stamps that go back injected, and checks that the model's
`robot_status` counts each. The model must take those three cameras and, past
its deadline, repeat a late one (`on_late="repeat_last"`).

`test_participant_e2e.py` joins the robot's session with a `Participant` as
`viewer`, a role the reference policy declares that does not step: it watches
`scene`, gets the joined actions, lists the commands its `joined` gives it and
cannot send `observe`, which only a role that steps may send. Joining as
`robot`, which steps, is refused.
