# Reactor Robot SDK — Python

Connect a robot to a [Reactor](https://reactor.inc) policy model: stream what
the robot observes, receive the actions the policy computes, and join its
session as an operator or as any other role the model declares.

`reactor-robot-sdk`, imported as `reactor_robot`. Its wheel carries
`libreactor_robot`, the Robot SDK's native library; it has no runtime
dependencies and does not need `reactor-sdk`.

## Install

```bash
pip install reactor-robot-sdk      # Python 3.10+
pip install "reactor-sdk[robot]"   # the same, with reactor-sdk; also as reactor_sdk.robot
```

## Quick start

A robot sends captures and gets actions:

```python
from reactor_robot import Robot

robot = Robot("my-policy", api_key="...", hz=30,
              cameras={"scene": camera.read}, state=read_state,
              on_actions=lambda a: arm.play(a.chunk))
robot.run()                                   # connects, ticks until Ctrl-C, closes
```

An operator joins the robot's session, watches its cameras and runs episodes:

```python
from reactor_robot import Operator

op = Operator.connect(robot.session_id, token)
op.watch(["scene"])
op.start_episode(task="pick the cube")
```

Any other client joins as a role the model declares, with `Participant`. The
role is required and must not step the policy; `send_command` sends only the
commands the model's `joined` lists for it:

```python
from reactor_robot import Participant

viewer = Participant.connect(robot.session_id, token, role="viewer")
viewer.watch(["scene"])
viewer.on_actions(lambda a: print(a.step, sorted(a.frames)))
print(viewer.commands)                        # what "viewer" may send
viewer.close()
```

`Robot(..., role=...)` and `Operator.connect(..., role=...)` join as another
role than `robot` and `operator`: a robot's role must step the policy, an
operator's must not.

## Using the SDK

> **Experimental.** `reactor_robot` and the policy models it talks to, built on
> reactor-runtime's `ReactorRobotApp` (3.14.0 or later), may change in a minor
> release.

`reactor_robot` connects a robot to a policy model: it streams
what the robot observes and receives the actions the policy computes. Every
observation is a capture with one stamp, read once from the robot's clock, and
every `Actions` names the stamp of the capture it answers.

```python
from reactor_robot import Robot

with Robot("my-policy", api_key="...") as robot:   # connects; closes on the way out
    robot.on_actions(lambda a: print(a.step, a.capture_time_us, a.chunk[0]))

    with robot.capture() as cap:
        cap.frame("scene", image)          # (height, width, 3) uint8 RGB
        cap.state({"joints": joints})      # the keys the model reads
        robot.send(cap)                    # never waits on the encoder

    robot.dispatch(timeout=1.0)            # runs the actions callback on this thread
```

- A call that goes over the network returns a `RobotFuture`: `await` it from async
  code, or block on it with `result(timeout)`; `done()` and `cancel()` too. No call
  has a `_blocking` or `_async` twin. `connect()` is one:
  `robot = await Robot(...).connect()`, or `Robot(...).connect().result(30)`, and
  `async with Robot(...) as robot:` works as `with` does.
- `connect()` tries again after each failure of the moment (the network, a session
  not ready in time, a server error) until the session is ready, so bound it with
  the timeout of `result()` and cancel it then. With an `api_key`, the key is
  exchanged for a token once, before that: a failed exchange, of the network or
  the server included, ends the future at once rather than being tried again.
  The robot resumes none of the model's outputs, so it receives no media.
  Streamed mode only.
- The actions callback never runs on the library's thread. Set from inside a
  running event loop, it runs on that loop and may be `async def`; otherwise it
  runs on whichever thread calls `dispatch()`. Either way: once per step, in
  order, one at a time.
- Without a loop, only the newest chunk waits for `dispatch()`: a newer one
  replaces it, so after a stall the robot never acts on stale chunks, and
  `robot.dropped_actions` counts those replaced. `on_actions(cb, maxsize=n)`
  keeps the newest `n` instead, and `maxsize=None` keeps them all.
- `send()` consumes the capture, whether or not it succeeds. Leaving the `with`
  block closes it to more frames; leaving it on an exception releases it unsent.

Or let the SDK run the loop. Register what to read, as calls or decorators, and
`run()` ticks at a fixed rate, one stamp per tick, reading every camera and the
state in parallel:

```python
robot = Robot("my-policy", api_key="...", hz=30)

@robot.camera("scene")
def scene():
    return camera.read()                   # (height, width, 3) uint8 RGB, or None

@robot.state
def state():
    return {"joints": arm.joints()}

@robot.on_actions
def act(actions):
    arm.play(actions.chunk)

robot.set(task_description="pick the cube")
robot.run()                                # connects, runs until Ctrl-C, closes

# or all in one call
Robot("my-policy", api_key="...", hz=30, cameras={"scene": camera.read},
      state=state, on_actions=act).run()
```

- The ticks never drift: tick `n` is due at `start + n / hz`, and those the loop
  falls a whole period behind on are skipped. `hz` defaults to the rate the model
  states.
- Each reader runs on a thread of its own and has half a period to return; what is
  late is left out of that tick, and a reader that raises is logged and asked again
  at the next one. `run_stats` counts what each did.
- A camera with a reader must be one the model declares and the robot publishes:
  `connect()` fails with `UnknownCameraError`, naming the camera and the ones it
  could be. `cameras={...}` publishes just the cameras it names.
- `robot.set(**fields)` sets each field as the model's `set_<field>` command, at
  every connect, before the cameras are published, and at once while connected. A
  field the model does not have fails the connect.
- `run()` runs the actions callback on its own thread, as `dispatch()` does. Ctrl-C
  stops the run and is raised again. From async code, use `start()` and `stop()`.

Each attempt at a task runs as an episode, for the length of a `with` (or
`async with`) block:

```python
with robot.episode(task="pick the cube", seed=7, metadata={"scene": "a"}) as ep:
    ...  # capture and send; each Actions carries ep.id as its episode_id
```

- Entering starts the episode once the model announces it; leaving ends it, as
  aborted when the block raised. An episode the model already ended (its step
  limit, an operator, a reset) is left as it is, and the block's exception always
  propagates.
- The actions callback never gets a chunk of an episode other than the one
  running: one still on its way or waiting for `dispatch` after its episode
  ended, or after the next one started, is dropped. The last chunk before the
  model's own step limit may still run until the next episode starts. A chunk
  the callback already has goes on. `robot.execute` stops at the row it reached
  as another episode starts. A model without episodes names none (`episode_id`
  is `None`), and its chunks are all handed on.
- `ep.end("success").result()` says how the attempt turned out: `"success"`,
  `"failure"` or `"aborted"`, with an optional `detail` for a person to read. Use
  it when the robot can tell by itself, as a simulator can; otherwise an operator
  says it. An episode ended without a result is recorded as `aborted`, also when
  the block ends normally.
- `robot.start_episode(...)` and `robot.end_episode(ep, result, detail).result()`
  do the same without a block.

For an evaluation, `ep.run(max_steps)` runs an episode until it ends, and
`run_episodes` runs a number of them in a row, with a hook before each to set
the scene, and returns one `EpisodeSummary` per episode:

```python
results = robot.run_episodes("pick the cube", 10, before_each=reset_scene, max_steps=200).result()
for r in results:
    print(r.episode.id, r.result, r.steps, r.duration_ms, r.reached_max_steps)
```

- An episode ends by the model (its step limit, a reset), by another client (an
  operator declaring `success` or `failure`), or by the robot once it handed on
  `max_steps` chunks of it, which the model reports as `aborted`. `result`,
  `steps` and `duration_ms` are the model's.
- `ep.run()`, `run_episodes()`, `ep.end()`, `ep.steps()` and `ep.record()`
  go over the network, so they return a `RobotFuture`: `await` it, or block on
  it with `result(timeout)`. They hold no lock of the robot while they wait, so
  `stop()`, `send()` and the other calls go on meanwhile, from any thread or a
  signal handler. Keep sending captures while an episode runs: they are what
  make the policy step. `before_each` runs on the run's own thread.
- Cancelling the future of `run_episodes` cancels the run.
- When the run stops early, on an error or on Ctrl-C, it attempts to end the
  episode in progress as aborted. If ending it fails, the original run error is
  preserved and the episode may remain running. The exception keeps the
  episodes that finished before as `error.finished`. Ctrl-C cancels the run and
  is raised again once the abort attempt finishes.

An episode belongs to the session, not to the robot: an operator or an
evaluation script may start and end one too. `on_episode` hears each boundary,
whoever sent it, so the robot can go home between attempts, or a simulator can
build the scene an episode's metadata names:

```python
@robot.on_episode
def boundary(b):
    if isinstance(b, Episode):                       # task, seed, metadata
        sim.reset(b.metadata["scenario"], b.seed)
    else:                                            # EpisodeEnded: result, detail
        arm.home()
```

- It hears each start and each end once, the start of an episode the robot
  started itself included, in the order the model sent boundaries and actions:
  an episode's start before its first chunk.
- Without an event loop it runs on the actions thread, so actions wait for it;
  a slow scene reset delays the first chunk, not a chunk of another episode.

A model that saves step results keeps what each step of an episode did:
`ep.steps()` reads them back, and `ep.record(path)` copies them to a directory
that `reactor-robot export` turns into a LeRobot dataset or an MCAP file:

```python
for step in ep.steps().result():  # an EpisodeStep per step, in order
    print(step.number, step.capture_time_us, step.chunk, [f.name for f in step.files])
ep.record("episodes/0001").result()
```

```sh
cargo build -p reactor-robot-ffi --release --features export
target/release/reactor-robot export episodes/0001 --format lerobot --out dataset
target/release/reactor-robot export episodes/0001 --format mcap --out episode.mcap
```

- The model keeps each step for 300 s from when it saved it, whether the session
  still runs or not: read or record an episode while it runs or right after, and
  before `close()`. `record` keeps it for good.
- Each step has its `step.json` (the capture it observed, its episode, the chunk
  it computed, and whether that chunk reached the clients) and `episode.json`.
  With the model's `save_observations`, also `inputs.mp4` (each camera's frame)
  and `state.json`. A step whose `generate()` raised keeps nothing and is left
  out.
- The LeRobot dataset has one row per step: the state's numbers by their path in
  it (`observation.state`), the first row of the chunk (`action`), the capture's
  stamp (`observation.capture_time_us`), and an H.264 video per camera, its
  frames moved from the steps without decoding. Rows play at the median rate of
  the captures (`--fps` sets one). Image statistics are left to LeRobot, and a
  model whose `history` is above 1 saves windows of frames, which are refused.
- The MCAP file has the episode on `/episode`, each `step.json` on `/step`, each
  state on `/state`, and each camera's frames on `/camera/<camera>` as
  `foxglove.CompressedVideo`, all logged at the capture's stamp.

The SDK can play each chunk too, and tell the robot when to rest. `execute`
hands each row of a chunk to your callback when it is due on the robot's clock,
`dt_ms` apart from the capture it answers; late rows are skipped, and a newer
chunk replaces the rows of the one before. Once a chunk's rows were reached,
the robot reports how many played, so a model that waits for the robot steps
again. `on_hold` hears, once per hold, why the robot has no fresh actions
(`no_actions` within `action_timeout_ms`, `actions_failed`, `disconnected`,
`episode_ended`, `policy_disabled`, `halted`); the next chunk ends the hold.

```python
@robot.execute(on_error="halt")
def play(row):                                    # an ActionRow, when it is due
    check(row.values)                             # raises: no row after it plays
    arm.command(row.values)

robot.on_hold(lambda hold: arm.stop())            # hold.reason, hold.detail
robot.on_connection(lambda e: print(e.state, e.attempt))
```

`halt()` stops the rows: those not played yet are dropped, and no chunk plays
until `resume()`, whatever becomes of the episode or the connection. The robot
stays connected, so the session goes on.

```python
robot.halt("operator stop", timeout=0.5)          # True: no row is on its way
arm.hold_position()
...
robot.resume()                                    # moves again with a fresh chunk
```

- `stop()` is not `halt()`: it ends the captures of `run()`, and the chunk
  received still plays to its end. So does it after `episode_ended`,
  `policy_disabled` and `actions_failed`: an `on_hold` callback that moves the
  arm calls `halt` first.
- `execute(on_error="halt")` halts when the callback raises. Without it, the
  next row plays.
- After `resume()`, only a chunk of a capture taken since plays, so nothing
  computed before the halt moves the arm.
- `halt()` is safe in a signal handler. It is no emergency stop: it stops what
  the SDK plays, not the motors. Keep the robot's own stop within reach.

## Telling the model a chunk was played

Some policies wait for the robot to finish a chunk before they plan the next
one (`trigger = "executed"` in their `ReactorRobotApp`), so they never plan from
an observation taken while the robot was still moving. They wait for the
robot's report of how many rows of the chunk it played. Who sends that report
depends on how the robot plays its chunks:

| The robot plays each chunk… | The report |
|---|---|
| with `execute`, row by row on the robot's clock | sent by `execute`; do nothing |
| itself, from `on_actions` or `await robot.send(cap)`: a simulator stepping through the chunk, or a controller handed the whole chunk | call `robot.executed(rows)` once the chunk is done |

```python
actions = await robot.send(cap)
if actions is not None:                   # None: the policy had nothing new to play
    played = env.play(actions.chunk)      # your simulator or controller
    robot.executed(played)                # before the next capture
```

`rows` is the number of rows played, from the chunk's first row: `len(actions.chunk)`
for a chunk played to its end, fewer for one stopped early. Call it once per
chunk, before the next capture. Without it, a policy that waits for the robot
answers the first capture and then waits. A robot that uses `execute` is refused
(`InvalidArgumentError`): `execute` reports already, and a second report could
contradict it. A policy that does not wait reads the rows on its next
observation, and calling `executed` for it is harmless.

A robot that loses its session reconnects on its own: it holds with
`disconnected`, tries again 250 ms later, doubling the wait up to 5 s, resumes
the same session (or starts a new one when the runtime no longer keeps it),
then joins, sets the fields given to `set` and publishes its cameras again. The
frames it had queued are dropped, so each camera starts the new connection on a
keyframe of a fresh capture, and a run goes on throughout. `on_connection`
follows it: `disconnected`, `reconnecting` before each attempt, then
`reconnected`, or `failed` once it gave up and is disconnected.
`Robot(..., reconnect=False)` turns it off, and `reconnect={"initial_ms": ...,
"max_ms": ..., "max_attempts": ...}` tunes it.

An `Operator` joins the session a robot started, by its id, and watches what the
model shows. A model shows each camera it reads on an output of its own, the
camera's view, `<camera>_view`:

```python
from reactor_robot import Operator

op = Operator.connect(session_id, token)         # every output still paused
op.watch(["scene"])                               # resumes scene_view only
op.close()                                        # leaves; the session goes on
```

- `watch(names)` watches exactly those names: a camera's name resumes its view,
  any other name must be an output and resumes it. Everything else is paused,
  including what an earlier `watch` resumed; `watch([])` pauses everything. A
  name that is neither raises `UnknownTrackError` and changes nothing.
- `actions()` is an async iterator over each step's actions as `OperatorActions`,
  in the order they arrived; `on_actions(cb)` takes a callback instead, run on
  your event loop or on the thread that calls `dispatch()`. Each one carries
  `frames`, the frame of every watched camera with the capture's
  `capture_time_us`, looked up among that view's last two seconds of frames
  (`frame_window_ms` on `connect`), and `missing`, the watched cameras whose
  frame was lost, never arrived or is too old. The frame often arrives after
  the actions, as video is slower than the data channel: the operator holds
  the actions until each watched view shows their frame, or a later one, which
  means it never comes. Nothing waits on a clock. Up to 64 events are held:
  past that, the oldest held actions go with their camera in `missing`.

```python
async for a in op.actions():
    frame = a.frames.get("scene")                 # the frame the step observed
    print(a.step, a.chunk[0], a.missing)
```

- `on_frame(cb)` gets every frame of the watched outputs as it arrives, to show
  the live cameras: the camera's name and a `ViewFrame` (BGRA pixels and the
  capture's `capture_time_us`; None for a frame with no stamp). It holds only
  the newest frame of each camera the callback has not had yet, so a slow
  callback sees fewer frames, not older ones.

```python
op.on_frame(lambda camera, frame: show(camera, frame.data, frame.width, frame.height))
```

An operator also follows the session's episodes, and may start one and end the
one running, saying how it turned out. The robot sees that end as any other:
its `run_episode` returns with the operator's result, and it plays no chunk of
the episode after it.

```python
op.start_episode(task="pick the cube")            # an Episode, once announced
async for ep in op.episodes():                     # each episode as it starts
    async for a in ep:                              # its actions, until it ends
        if done(a):
            await asyncio.to_thread(op.end_episode, "success", detail="in the bin")
    print(ep.episode.id, ep.ended.result, ep.ended.steps)
```

- `end_episode(result, detail)` ends whichever episode runs, with `success`,
  `failure` or `aborted` (the model's default when none is given), and returns
  the `EpisodeEnded` the model announced, or None when none ran.
- `on_episode(cb)` gets an `Episode` at each start and an `EpisodeEnded` at each
  end, on the thread or loop of the actions callback. Boundaries and actions are
  delivered in the order received from the model: an episode's start before its
  first actions, but actions of an episode may still arrive after its end, so
  an `EpisodeEnded` is not the last thing heard of that episode. An operator
  that joins while an episode runs hears its end, not its start; `episodes()`
  leaves such an episode out.

An operator sends the model's other commands on its own connection: those the
model's `joined` lists for its role, which `commands` holds, such as the
policy's inputs and `set_policy_enabled`.

```python
op.commands                                       # ("set_task", "set_policy_enabled", ...)
op.send_command("set_policy_enabled", {"enabled": False})   # the robot holds
reply = op.send_command("get_robot_status")       # {"type": ..., "data": ...}, or None
```

- `send_command(command, data)` blocks for one round trip and returns the
  model's reply, or None when it answered with no message, as a generated
  `set_<field>` does. A command the role may not send raises
  `CommandNotAllowedError`, and nothing is sent.

## Development

```bash
mise run lint:robot-python              # ruff check + format, mypy
mise run test:robot-python              # pytest, against a faked library
mise run build:robot-wheel              # cargo build --release, then a wheel with it bundled
mise run test:robot-python:integration-tests   # against local robot-echo runtimes
```

### The native library

At import time `libreactor_robot` is resolved in three places, in order:
`REACTOR_ROBOT_LIB`, then next to the installed package (where the wheels put
it), then `target/release/` in an enclosing checkout. Build it with
`cargo build -p reactor-robot-lib --release`. Tests that need it skip without
it.

## License

Apache-2.0 — see [`LICENSE`](https://github.com/reactor-team/reactor-client-sdks/blob/main/LICENSE).
