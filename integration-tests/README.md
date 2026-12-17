# Local runtimes for the SDK integration suites

Every SDK's integration suite (`sdks/*/integration-tests`, and Swift's
`IntegrationTests`) runs in CI against `reactor-runtime` processes the job
starts itself. The suites connect to them directly, in the SDKs' local mode,
with no coordinator in between. No run shares capacity, quota or a session
with any other run, so a stack of PRs pushed at once cannot exhaust anything,
and no secret is needed, so fork PRs run the suites too.

The platform path (the coordinator's create, poll and delete calls, tokens,
placement) is exercised before anything ships: each `release-*.yml` runs the
same suites against production before it publishes.

## The model

`echo/` is the model the runtimes serve, a `ReactorApp`. It loops the
client's webcam and microphone back and carries the surface the suites assert
on: the commands `set_effect`, `set_intensity`, `set_overlay_image`,
`get_status` and `get_streams`, the `effect_changed`, `status` and `streams`
messages, the tracks `webcam`, `mic`, `main_video` and `main_audio`, recording,
and stepped sessions. `get_streams` answers with the samples each stream sent
`mic`, by stream id, and the streams that ended. A suite that needs more of a
model adds it here.

## The robot policy

`robot-echo/` is the robot policy the Python suite's `reactor_sdk.robot` tests
run against, a `ReactorRobotApp`. Each step answers its observation with
what it observed: every action's `extra` holds `skew_us`, the stamp of each
camera's frame minus the observation's stamp, and `state`, the state it
paired with them. `ROBOT_ECHO_VARIANT` picks what a runtime serves:

| Variant | Port in CI | Variable | |
|---|---|---|---|
| `streamed` | 18082 | `REACTOR_ROBOT_API_URL` | One camera, `scene`, shown on `scene_view`; an observation starts an episode when none runs. Streamed and stepped sessions. |
| `cameras` | 18083 | `REACTOR_ROBOT_CAMERAS_API_URL` | `scene`, `wrist_left` and `wrist_right`; a late camera's last frame is repeated. |
| `episodes` | 18084 | `REACTOR_ROBOT_EPISODES_API_URL` | One camera; the policy runs only inside an episode a client starts, and saves what it observed. |
| `history` | 18085 | `REACTOR_ROBOT_HISTORY_API_URL` | One camera; each observation holds a window of 3 instants 100 ms apart, and each action echoes the colour of the frame at each. Streamed and stepped sessions. |
| `executed` | 18086 | `REACTOR_ROBOT_EXECUTED_API_URL` | One camera; the policy waits for the robot's `executed` report of each chunk before its next step (`trigger = "executed"`). |

The robot app first shipped in `reactor-runtime` 3.14.0, so
`scripts/local-runtime.sh` installs the release `robot-echo/requirements.txt`
pins into a venv of its own, apart from `echo/`'s. It starts these
runtimes only when `ROBOT_RUNTIMES` lists them; only the Python jobs do.
`REACTOR_LOCAL=true` sends the robot tests to them with the rest of the
suite. `REACTOR_ROBOT_LOCAL=true` sends only the robot tests to them while
the rest runs against a platform: the Python release workflow does this,
since no platform model serves the robot policy to the CI key.

One robot test does not run against a local runtime: the managed loop needs
its model to close the robot's connection, which a model has no way to do on
a local runtime.

## Running a suite locally

```sh
mise run integration:runtime:start      # needs uv; returns once both are ready
REACTOR_LOCAL=true \
REACTOR_API_URL=http://localhost:18080 \
REACTOR_SECOND_API_URL=http://localhost:18081 \
  mise run test:python:integration-tests

# With the robot policy's runtimes too, for the reactor_sdk.robot tests:
ROBOT_RUNTIMES="streamed:18082 cameras:18083 episodes:18084 history:18085 executed:18086" mise run integration:runtime:start
REACTOR_LOCAL=true \
REACTOR_API_URL=http://localhost:18080 \
REACTOR_SECOND_API_URL=http://localhost:18081 \
REACTOR_ROBOT_API_URL=http://localhost:18082 \
REACTOR_ROBOT_CAMERAS_API_URL=http://localhost:18083 \
REACTOR_ROBOT_EPISODES_API_URL=http://localhost:18084 \
REACTOR_ROBOT_HISTORY_API_URL=http://localhost:18085 \
REACTOR_ROBOT_EXECUTED_API_URL=http://localhost:18086 \
  mise run test:python:integration-tests
mise run integration:runtime:stop
```

Any suite works the same way. The Android emulator reaches the host as
`10.0.2.2`, so it takes `http://10.0.2.2:18080` and `http://10.0.2.2:18081`.

`scripts/local-runtime.sh` keeps its venvs, the pid files and one
`runtime-<port>.log` per runtime in `integration-tests/.runtime/`. CI uploads
the logs when a suite fails.

| Variable | Default | |
|---|---|---|
| `LOCAL_RUNTIMES` | `2` | How many runtimes to start. |
| `LOCAL_RUNTIME_PORT` | `18080` | The first one's port; the rest follow. |
| `ROBOT_RUNTIMES` | none | The robot policy's runtimes to start too, as `variant:port`, space separated. |
| `ORPHAN_TIMEOUT_SECONDS` | `3` | How long a runtime keeps a session no client is attached to. |

## What local mode changes in the suites

A local runtime is not a platform, and four things differ. Each suite handles
them the same way:

- **One session per runtime.** A runtime refuses a new session (409) while
  the previous one is still closing, or orphaned by a client that went away
  without stopping it (`close()`, a failed test). The suites' connect helpers
  retry that for up to 30 s in local mode, and the runtimes start with a 3 s
  orphan timeout so the wait is short. Swift runs its tests one at a time
  against a local runtime.
- **A second session at once needs a second runtime.** The few tests that
  hold two sessions together, or open their own client beside a class's
  shared session (Java, Android), connect to `REACTOR_SECOND_API_URL`, and skip
  without it.
- **One fixed session id.** A runtime reports the same id for every session
  and records under ids of its own, so the checks that compare session ids
  run only against a platform.
- **No authentication.** A runtime takes no key, so the tests about tokens and
  keys run only against a platform.

## Updating the runtime

The runtime version is pinned twice and both move together:
`echo/requirements.txt` (what `scripts/local-runtime.sh` installs) and
`echo/reactor.yaml`'s `build.runtime_version`.
