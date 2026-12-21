# Python SDK integration tests

`reactor_sdk.Reactor`'s actual public API — real `libreactor_ffi`, real WebRTC —
against a real model in production (`reactor/echo` by default). Nothing in this
chain is mocked; that's the point. Unlike `sdks/python`'s unit tests
(`mise run test:python`, a faked `get_lib()` per the `sdk-from-ffi` skill's
"Testing" section), this is the one place the whole path — SDK, FFI, WebRTC,
coordinator, model — actually runs end to end, so it's what catches a
regression the unit suite's fixtures agree with by construction. Mirrors
`sdks/js/integration-tests/`; see that suite's own README for the fuller
design rationale, most of which applies unchanged here.

## Running it

```sh
export INTEGRATION_TESTS_REACTOR_API_KEY=...   # never pass this on a command line — export it
mise run test:python:integration-tests
```

Or directly — useful for iterating on one test without paying the full task's
build step each time. `reactor_sdk` talks to `libreactor_ffi` through ctypes, and
`reactor_sdk.robot` to `libreactor_robot`, so the native libraries have to
actually be built first, from the repo root:

```sh
cargo build -p reactor-ffi -p reactor-robot-lib --release
```

Then, from `sdks/python`:

```sh
uv run --group dev pytest integration-tests/tests -v
```

A dedicated key, the same `INTEGRATION_TESTS_REACTOR_API_KEY` the JS suite uses —
this one exists only to run these suites, in CI and locally alike. Unlike the JS
harness, nothing here mints a JWT up front: the Python SDK exchanges an API key
for a token itself, inside `connect()` (`_auth.py`'s `fetch_jwt`, called from
`client.py`'s `_resolve_token`) — there's no browser boundary to keep the key
away from, so it's just handed to `Reactor(api_key=...)` (see `conftest.py`'s
`new_reactor`).

## What it tests, and how

No `harness/` — nothing to serve. Each spec under `tests/` drives
`reactor_sdk.Reactor` directly, the same way `sdks/python/examples/*.py` do by
hand: connect, `send_command`, publish/pause/resume/unpublish a track, upload a
file, request a clip — and asserts on real return values, real events, and real
pixels read back out of `on_frame`. `conftest.py`'s `solid_rgb_frame` /
`solid_rgb_png` are deterministic, synthetic media (not a webcam/mic) so pixel
assertions on `reactor/echo`'s effects are exact rather than dependent on
whatever a fake device happens to generate — the same reasoning as the JS
suite's synthetic canvas/audio-tone fixtures.

`reactor/echo`'s own command surface (`set_effect`, `set_intensity`,
`set_overlay_image`) is what most of the pixel assertions ride on — see
`~/dev/reactor-models/echo/echo_model.py` for what it actually does with each.
Two things this suite covers that the JS one structurally can't:
`test_tracks_and_frames.py`'s frame-trailer assertions (native-only — a browser
gets a `MediaStreamTrack` with no per-frame hook) and `send_command`'s typed
data replies (example 08's territory, not yet a browser-side equivalent).

`test_concurrency_and_races.py` is not parity with anything in `sdks/js/
integration-tests/` — it exists because the JS SDK needed `AwaitQueue` (PR #137) to
survive connect/disconnect racing in-flight calls, and PR #136 fixed the
equivalent race one layer down, in `reactor-core`/`reactor-wasm`/`reactor-ffi`,
which is the layer Python's `Reactor` calls into directly. It did find one gap
of its own, in `close()`'s teardown rather than in connect/disconnect — fixed
in #139, see "Known, currently-failing issue" below for what's still open.

## Pointing this at a local runtime instead of production

Every knob is an env var, read by `conftest.py` — the same names
`sdks/js/integration-tests/harness/src/config.ts` uses:

```sh
REACTOR_LOCAL=true REACTOR_API_URL=http://localhost:8080 REACTOR_MODEL_NAME=my-model \
  uv run --group dev pytest integration-tests/tests -v
```

`test_robot_streamed_e2e.py` drives `reactor_sdk.robot.Robot` instead, against
the reference robot policy, `reactor/robot-echo` by default; point it at
another with `REACTOR_ROBOT_MODEL_NAME`. Its module docstring says what it
expects the model to return. `test_operator_e2e.py` adds a
`reactor_sdk.robot.Operator` that joins the robot's session and watches its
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
`on_hold` listen while a second client has the model close the robot's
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

`REACTOR_LOCAL=true` skips auth entirely (`Reactor(local=True)`'s own docs:
"relaxes TLS verification and skips auth") — the same permanent gap the JS
suite documents: nothing here can exercise the API-key-to-JWT exchange or an
auth-failure error path (`UnauthorizedError`, ...) against a local runtime.

## Issues found building this suite

Found by running this suite against prod for real, all fixed. Session
adoption needing a token bound to the session (see `test_multi_connection.py`'s
module docstring), `Reactor.close()` abandoning in-flight operations (fixed in
#139; see `test_concurrency_and_races.py`'s module docstring), and
`reactor/echo`'s own per-session state leak (`effect`, `intensity`,
`_overlay` bleeding across sessions that should be isolated — REA-5931,
fixed upstream in `reactor-models#329`, confirmed live in prod). The pixel
assertions the leak used to break — `test_tracks_and_frames.py`'s
`test_set_effect_invert_is_visible_on_main_video`,
`test_multi_connection.py`'s `test_joiner_observes_state_the_creator_set`,
and `test_upload_and_conditioning.py`'s
`test_set_overlay_image_at_full_strength_dominates_output` — are back on.
