# Reactor Python SDK

[![PyPI: reactor-sdk](https://img.shields.io/pypi/v/reactor-sdk.svg?label=reactor-sdk)](https://pypi.org/project/reactor-sdk/)
[![PyPI Downloads](https://img.shields.io/pypi/dm/reactor-sdk.svg?label=downloads)](https://pypi.org/project/reactor-sdk/)
[![build](https://img.shields.io/github/actions/workflow/status/reactor-team/reactor-client-sdks/ci.yml?branch=main)](https://github.com/reactor-team/reactor-client-sdks/actions)
[![License: Apache-2.0](https://img.shields.io/badge/license-Apache--2.0-blue.svg)](https://github.com/reactor-team/reactor-client-sdks/blob/main/LICENSE)

Connect your Python app to a live [Reactor](https://reactor.inc) model: send
commands, receive real-time video and audio. Built for scripts, servers and
computer-vision pipelines, authenticating with your API key server-side.

## Install

```bash
pip install reactor-sdk            # Python 3.10+, no runtime dependencies
pip install "reactor-sdk[audio]"   # adds PortAudio, for the microphone/speaker helpers
```

### Supported platforms

Each release ships one wheel per platform, carrying a prebuilt `libreactor_ffi`
for it. There is no source distribution: the package is useless without that
native library, and building it needs a Rust toolchain and a libwebrtc download.

| Platform | Wheel | Requires |
|---|---|---|
| Linux x86_64 | `manylinux_2_34_x86_64` | glibc 2.34+ (Ubuntu 22.04, Debian 12, RHEL 9, Amazon Linux 2023) |
| Linux aarch64 | `manylinux_2_34_aarch64` | glibc 2.34+ |
| Linux musl x86_64 | `musllinux_1_2_x86_64` | musl 1.2+ (Alpine Linux) |
| Linux musl aarch64 | `musllinux_1_2_aarch64` | musl 1.2+ (Alpine Linux) |
| macOS arm64 | `macosx_11_0_arm64` | macOS 11+ |
| macOS x86_64 | `macosx_13_0_x86_64` | macOS 13+ — libwebrtc's floor on this architecture |
| Windows x86_64 | `win_amd64` | Windows 10+ |

Any interpreter 3.10 or newer works on all of them: the SDK reaches the library
through `ctypes` and links no libpython, so the wheels are tagged
`py3-none-<platform>` and there is nothing per-version to match.

Anything outside that table — musl older than 1.2, glibc older than 2.34, 32-bit,
Windows on ARM — has no wheel, and **pip will not say so**: 0.8.0 and earlier
were a single `py3-none-any` wheel that installs anywhere, so pip walks back to
one of those and leaves you on an older SDK with a different API. Pin a floor to
turn that into an error:

```bash
pip install "reactor-sdk>=1.0"
```

To run somewhere with no wheel, build the library yourself and point the SDK at
it with `REACTOR_FFI_LIB` — see [Development](#development).

## Quickstart

```python
import asyncio
from reactor_sdk import Reactor, ReactorStatus

API_KEY = "..."


async def main():
    async with Reactor(model_name="my-model", api_key=API_KEY) as r:

        @r.on_status(ReactorStatus.READY)
        def on_ready(status):
            asyncio.create_task(r.send_command("set_prompt", {"prompt": "a forest at dawn"}))

        await r.connect()

        @r.track("video_output").on_frame
        def render(frame):
            print(f"frame: {frame.shape}")

        await asyncio.sleep(30)   # keep the session open while frames arrive


asyncio.run(main())
```

## Tracks

A model declares its tracks: each has a name, a kind (`video` or `audio`) and a
direction — `sendonly` you push into, `recvonly` you receive from.

### Getting one

```python
reactor.track("video_output")     # by name
reactor.tracks                    # every declared track, as a list
```

`reactor.tracks` is a list with filters, for when you would rather describe the
track than name it:

```python
reactor.tracks.with_kind("video")                        # or TrackKind.VIDEO
reactor.tracks.with_direction("recvonly")                # or TrackDirection.RECVONLY
reactor.tracks.with_kind("audio").with_direction("recvonly").one()
```

Filters chain in either order. `one()` returns the single match, or raises naming
the candidates.

Naming a track before `connect()` works: register handlers first, and the name is
checked against the model's declaration as soon as it arrives.

### Receiving

```python
output = reactor.track("video_output")

@output.on_frame
def render(frame):                # RGB numpy array, (height, width, 3)
    ...

@output.on_raw_frame              # the same frames, unconverted
def forward(bgra, width, height, frame_id, timestamp_us, user_data):
    ...

await output.pause()
await output.resume()
```

Only that track's frames reach the handler. `on_frame` converts to a numpy array
and needs numpy; `on_raw_frame` hands over the bytes WebRTC already decoded — BGRA,
or interleaved i16 PCM on an audio track — and needs nothing.

To react as tracks arrive instead of naming them:

```python
@reactor.on_track
def arrived(track):               # fires once per declared track
    print(track.name, track.kind, track.direction)
```

### Sending

```python
camera = await reactor.track("camera").publish()   # or: await reactor.publish_track("camera")

camera.push_frame(frame)                          # numpy array: shape carries the size
camera.push_frame(bgra, width=640, height=480)    # bytes: size spelled out
camera.push_frame(frame, user_data=b"seq=1")      # tag the frame's metadata
camera.push_frame(frame, capture_time_us=t)        # stamp when it was captured
mic = await reactor.track("mic").publish()
mic.push_frame(pcm, sample_rate=16000)            # audio track: interleaved i16 PCM

camera.unpublish()
```

Audio accepts 8, 16, 24, 32, 44.1 and 48 kHz PCM, with `num_channels=1` (mono)
or `2` (stereo). WebRTC resamples locally to the negotiated send format. Pace
pushes at the capture rate; arbitrary chunks are buffered into 10 ms blocks.
A format change or disconnect discards any partial block. Local audio tracks
still share one synthetic capture device.

Several cameras capturing one moment are one moment: push them with the same
`capture_time_us` and that is what the far end reads, instead of the microseconds
apart the pushes happened to land. The value is a point on the engine's clock —
`time_micros()`, not `time.time()`.

```python
from reactor_sdk import time_micros

now = time_micros()
for camera, frame in views.items():
    camera.push_frame(frame, capture_time_us=now)
```

One `push_frame` and one `on_frame` for both kinds — the track knows which it is.
Asking for something its direction does not have raises, rather than doing nothing.

Publishing is what puts a sender behind the slot, so `push_frame` before it raises
`InvalidStateError` rather than accepting frames nothing carries. A publish lasts
as long as the session: a reconnect resumes recvonly tracks and nothing else, so
publish again after one — `track.published` says which side of that you are on.

### Audio devices

The SDK opens no audio device: a sendonly audio track carries only the PCM you
push, and a model's audio arrives at `on_frame` for you to play. Two helpers do
that, and need `reactor-sdk[audio]`:

```python
from reactor_sdk.audio_devices import Microphone, Speaker

speaker = reactor.tracks.with_kind("audio").with_direction("recvonly").one()
mic = await reactor.track("mic").publish()

with Speaker(speaker), Microphone(mic):
    await asyncio.sleep(30)
```

- `Speaker` plays a recvonly audio track, buffering the jitter between what arrives
  and what the device asks for. Feed it directly with `submit()` if the PCM comes
  from elsewhere.
- `Microphone` captures the default input device into a sendonly track. One at a
  time: every local audio track is fed from one shared device.
- Both raise when PortAudio is missing, so catch that if you would rather run
  silent.

Neither has an example yet — the samples below are video-only. Until one lands,
the docstrings on `Speaker` and `Microphone` are the reference.

## Errors

A failed call raises an exception with a code you can branch on:

```python
from reactor_sdk import ConflictError, ReactorError, UnauthorizedError

try:
    await reactor.connect()
except UnauthorizedError:
    ...                       # token missing, expired or out of scope
except ConflictError:
    ...                       # a previous run left the session orphaned
except ReactorError as error:
    if error.recoverable:     # a timeout, a 5xx, a transport that dropped
        await reactor.reconnect()
    raise
```

Every exception carries `.code`, `.message`, `.recoverable`, `.status`,
`.operation` and `.retry_after_ms`:

```python
except RateLimitedError as error:
    await asyncio.sleep((error.retry_after_ms or 1000) / 1000)
```

`ReactorError` is the base, and also what `on_error` hands you — the same object a
failed call raises, plus `timestamp_ms`:

```python
@reactor.on_error
def log(error):
    print(error.code, error.operation, error.recoverable)
```

Subclasses: `InvalidStateError`, `DisconnectedError`, `NetworkError`,
`RequestTimeoutError`, `TransportError`, `UnauthorizedError`, `NotFoundError`,
`ConflictError`, `RateLimitedError`, `BadRequestError`, `ServerError`,
`VersionMismatchError`, `DecodeError`, `SessionTerminalError`,
`MessageTooLargeError`, `AbortedError`, `RecorderDisabledError`, and for stepped
sessions `GenerationModeMismatchError`, `DataChannelChunkingRequiredError`,
`StepRefusedError`, `StepNotReadyError`, `StepCommandFailedError`,
`StepSessionEndedError`, `StepResultTooLargeError` and
`UnsupportedFrameEncodingError`.

A command the model itself rejects reports the model's own code, which this package
cannot enumerate — match on `error.code` for anything outside that list.

One failure is not in that family: exchanging an `api_key` for a token raises
`AuthError`, which is a `RuntimeError` and not a `ReactorError`. It happens inside
`connect()` when the client was given a key rather than a `jwt`, so catch it
alongside:

```python
from reactor_sdk import AuthError

try:
    await reactor.connect()
except AuthError:
    ...                       # the key itself was refused, or the auth host is unreachable
```

## Stepped generation

A model that supports it can generate one step at a time instead of streaming.
Ask for it when creating the client, then call `step()`: the runtime applies the
state (each key as the model's `set_<key>` command), then the commands, then any
input frames the step carries, generates, and the call returns what
the model produced on each output track. These are applied one by one, in that
order; a failure part-way does not undo the ones before it.

```python
from reactor_sdk import Reactor, StepCommand

reactor = Reactor("owner/model", api_key=key, generation="stepped")
await reactor.connect()          # GenerationModeMismatchError if the runtime cannot

camera = await reactor.track("camera").publish()
camera.push_frame(frame)         # reaches the runtime before the next step

result = await reactor.step(
    state={"prompt": "a red fox"},
    commands=[StepCommand("advance", {"frames": 4})],
)
for out in result.track("main_video").frames:
    out.array                    # numpy (height, width, 3) uint8 RGB
    out.metadata, out.capture_time_us
result.track("main_video").rate  # frames per second (audio: samples per second); 0.0 if unreported
result.elapsed                   # seconds the step's generate() took (or the model reported)
result.error                     # None, or why the model failed a step that ran
result.data                      # bytes the model returned with the step (a dict as JSON), or None
for f in result.files:           # extra files the model kept with the step
    f.name, f.content_type, f.size

await reactor.step()             # no arguments: a step on the model's current state
```

`Track.push_frame` keeps its signature: in a stepped session the frame goes to
the runtime over the data channel instead of RTP. Once the session is ready,
against a runtime that takes pushed frames, each push is sent at once, ahead of
any step after it, and one the channel cannot take is dropped and raised as an
error event. A frame pushed before the session is ready, or to an older runtime,
is buffered instead and sent with the next push or step. The buffer holds at most one data-channel
message's worth of frame bytes, so pushing faster than steps run drops the oldest
frames, across tracks; once the session's tracks are known, a push to a track the
session does not take as input is dropped with a warning. A step refused before it
goes out (outside a ready stepped session, or with malformed arguments) keeps the
buffered frames for the next step; past that they belong to the step whatever its
outcome, so one that fails or cannot be sent drops them too. Audio comes back as
`(channels, samples)` `int16`. `send_command` keeps working between steps, and
what it changes is what the next step uses. A file goes into a step the way it
goes into a command: upload it with `upload_file()` and put the `FileRef` in a
command's data, or as the value of an upload-typed state field.

### Encoded video in a step

A step can carry video already encoded as H.264, its bytes as they are: much
smaller than raw RGB, and no base64. The runtime decodes a track's encoded frames
before the step runs, so the model reads RGB frames exactly as if they had been
pushed raw. Give the frames of one step in decode order, starting at a keyframe —
with PyAV, the packets from the last keyframe to the frame the step is about:

```python
from reactor_sdk import EncodedFrame

frames = [EncodedFrame(bytes(p), width=1280, height=720) for p in window]
result = await reactor.step(media={"webcam": frames})

# The same, pushed ahead of the step:
for packet in window:
    camera.push_encoded_frame(bytes(packet), width=1280, height=720)
result = await reactor.step()
```

`width` and `height` are the frame each one decodes to. `media` takes raw RGB
arrays too, and its frames go after the ones pushed to the same track since the
previous step. A frame already sent to the runtime that does not decode raises an
`input_decode_failed` error event naming the track, whose next frame must then be
a keyframe. A step whose buffered frames do not decode, or that does not start at
a keyframe, raises `StepRefusedError`, naming the frame in `entry`. A runtime that
predates encoded frames refuses them the same way.

A step carries at most one data-channel message's worth of frames, and pushing
past that drops the oldest ones, whatever their track. For an encoded track that
is its keyframe, so a step left with the rest of that window raises
`StepRefusedError` before anything is sent, naming the track in `entry`. Keep
the window, and any raw frames sent alongside it, within one message.

A step that ran but that the model reported as failed returns normally, with
`result.error` set. `result.data` is what the model returned for the step
besides its media: the bytes it returned as they are, or a dict encoded as JSON
(`json.loads(result.data)`), and `None` when it returned none. It comes in the
same message as the frames, so a model whose output is data alone needs no
output track. `result.files` names the files the model kept with the step;
their bytes are fetched over HTTP from the session's step results
(`GET /sessions/{id}/steps/{index}`, which lists each with a download URL and
answers 202 while they are still being stored). A step the runtime refuses raises
`StepRefusedError`; one the session cannot take yet raises `StepNotReadyError`;
one whose state key or command failed raises `StepCommandFailedError` (none of
these three ran; a request that fails the runtime's check changes nothing,
while a step the model's `process_input()` turns down keeps its state keys and
commands applied and its frames buffered on the model's input tracks, where the
next step can read them, so don't resend them; a failed call keeps the calls
before it applied;
both name the part at fault in `entry`, and `StepCommandFailedError` the
handler's own code in `command_code`); one whose output
does not fit in a message raises `StepResultTooLargeError`. A message's limit is
the smaller of the client's `max_message_size=` (default 256 MiB) and the
runtime's, which is 64 MiB unless the model raises it in its `reactor.yaml`
(`runtime.webrtc.max_message_size`). One whose session
ended before its result came raises `StepSessionEndedError` (whether it ran is
unknown); a request too large to send raises `MessageTooLargeError` (nothing was
sent). A stepped `connect()` raises `DataChannelChunkingRequiredError` when the
data channel did not negotiate chunking, which stepped sessions need. `clear_step_inputs()` drops
the frames buffered so far; frames already sent to the runtime are not recalled. `step_timeout=` bounds a step (default 300 s).
`numpy` is needed to read `.array`; `.data`, `.dtype` and `.shape` are there
without it. See [`examples/09_stepped_generation.py`](examples/09_stepped_generation.py).

## Recordings

```python
await reactor.download_clip(10, "clip.mp4")   # last 10 seconds, streamed to disk
await reactor.download_recording("full.mp4")  # whole session, streamed to disk

data = await reactor.download_clip(10)        # no path: the assembled bytes
```

- With a path the download streams straight to the file. Without one the whole clip
  is held in memory — fine for seconds, not for a session.
- The bytes are a fragmented MP4: the playlist's `#EXT-X-MAP` init segment, then
  its `.m4s` fragments. `ffplay`, VLC and mpv play the result as-is; a player
  wanting a faststart moov takes
  `ffmpeg -i clip.mp4 -c copy -movflags +faststart out.mp4`.
- A clip cut from mid-session keeps its original timestamps, so its reported
  duration runs from the session's start rather than from the clip's.
- `on_progress=lambda done, total: ...` follows the download, counting the init
  segment as its first part.

`download_clip()` is `request_clip(seconds)` plus the download. Use the two-step
form to inspect the `Clip` first — its markers, `session_id`,
`predicted_ready_at_ms` — or to decide whether to download at all:

```python
clip = await reactor.request_clip(10)
await download_clip(clip, "clip.mp4")         # the module-level function
```

## Connection statistics

```python
stats = await reactor.get_stats()
print(f"{stats.rtt_ms:.0f} ms, {stats.incoming_bitrate_bps or 0:,.0f} bps in")
```

- The two measured bitrates are derived **against the previous call**, so the first
  one after connecting reports `None` for them, and so does a call made less than
  200 ms after the last. Everything else is on every call. Poll a couple of seconds
  apart for a continuous reading.
- Every field that the engine has not measured yet is `None`, never zero — no RTT
  yet is not a zero-latency link.
- `stats.candidate_type` is `"relay"` when the session is going through TURN,
  which is the first thing worth knowing when latency is bad.
- `stats.inbound`, `stats.outbound` and `stats.candidate_pairs` carry the engine's
  own per-stream report: SSRCs, stream kinds, frame counters, NACK counts,
  retransmissions, decode time, and each candidate pair's own totals.
- Raises `InvalidStateError` unless the session is ready.

These are the same numbers the
[JS SDK](https://docs.reactor.inc/sdk-reference/types#connectionstats) reports for
the same connection: the same candidate pair (the one carrying media — nominated
*and* succeeded), the same byte counters, the same video stream. Two deliberate
differences:

- **An audio-only session still reports `jitter_s` and `packet_loss_ratio`.** Both
  come from the received video stream, as in the browser; with no video stream
  this falls back to the receive streams there are, where the browser reports
  nothing.
- **`inbound`, `outbound`, `candidate_pairs` and `relay_protocol` are extra.** The
  browser's own report has most of that; its SDK does not surface it.

## Robots

> **Experimental.** `reactor_sdk.robot` and the policy models it talks to, built on
> reactor-runtime's `ReactorRobotApp` (3.14.0 or later), may change in a minor
> release.

`reactor_sdk.robot` connects a robot to a policy model: it streams
what the robot observes and receives the actions the policy computes. Every
observation is a capture with one stamp, read once from the robot's clock, and
every `Actions` names the stamp of the capture it answers.

```python
from reactor_sdk.robot import Robot

with Robot("my-policy", api_key="...") as robot:   # connects; closes on the way out
    robot.on_actions(lambda a: print(a.step, a.capture_time_us, a.chunk[0]))

    with robot.capture() as cap:
        cap.frame("scene", image)          # (height, width, 3) uint8 RGB
        cap.state({"joints": joints})      # any JSON object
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
  running: one still on its way after its episode ended, or after the next one
  started, is dropped. A model without episodes names none (`episode_id` is
  `None`), and its chunks are all handed on.
- `robot.start_episode(...)` and `robot.end_episode(ep, aborted=...)` do the same
  without a block.

For an evaluation, `ep.run(max_steps)` runs an episode until it ends, and
`run_episodes` runs a number of them in a row, with a hook before each to set
the scene, and returns one `EpisodeSummary` per episode:

```python
results = robot.run_episodes("pick the cube", 10, before_each=reset_scene, max_steps=200)
for r in results:
    print(r.episode.id, r.result, r.steps, r.duration_ms, r.reached_max_steps)
```

- An episode ends by the model (its step limit, a reset), by another client (an
  operator declaring `success` or `failure`), or by the robot once it handed on
  `max_steps` chunks of it, which the model reports as `aborted`. `result`,
  `steps` and `duration_ms` are the model's.
- The run blocks without holding the robot: keep sending captures from another
  thread, or from an actions callback on an event loop, since they are what make
  the policy step. From async code, use `asyncio.to_thread`.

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
for step in ep.steps():  # an EpisodeStep per step, in order
    print(step.number, step.capture_time_us, step.chunk, [f.name for f in step.files])
ep.record("episodes/0001")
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
`episode_ended`, `policy_disabled`); the next chunk ends the hold.

```python
@robot.execute
def play(row):                                    # an ActionRow, when it is due
    arm.command(row.values)

robot.on_hold(lambda hold: arm.stop())            # hold.reason, hold.detail
robot.on_connection(lambda e: print(e.state, e.attempt))
```

### Telling the model a chunk was played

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
from reactor_sdk.robot import Operator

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

## Samples

Seven minimal examples in [`examples/`](https://github.com/reactor-team/reactor-client-sdks/tree/main/sdks/python/examples),
one per capability. Each adds exactly one call to the same spine — connect, give
the model what it needs, receive frames — so the diff against the first one is
the lesson. The same seven exist in every Reactor SDK.

| # | Script | Teaches |
|---|---|---|
| 01 | `01_connect_and_receive.py` | Connect, send the model's first command, read the reply, count frames. |
| 02 | `02_upload_image.py` | Upload a file and pass the `FileRef` into a command. |
| 03 | `03_pause_and_resume.py` | Pause and resume a track — nothing is generated while it is paused. |
| 04 | `04_publish_track.py` | Publish a track and push tagged frames into it. |
| 05 | `05_multi_connection.py` | Two clients on one session, the second adopting it by id. |
| 06 | `06_record_clip.py` | Request a clip and download it. |
| 07 | `07_frame_metadata.py` | Read the per-frame trailer: frame id, the sender's timestamp, `user_data`. |

Running them from a checkout needs the native library built first — see
[Before the first run](https://github.com/reactor-team/reactor-client-sdks/blob/main/sdks/python/examples/README.md#before-the-first-run).

```bash
export REACTOR_API_KEY=rk_...
uv run python examples/01_connect_and_receive.py
uv run python examples/06_record_clip.py 5 clip.mp4

pip install pygame                                        # for the window
REACTOR_SHOW=1 uv run python examples/04_publish_track.py  # sent | received
```

`REACTOR_SHOW=1` puts the stream in a window, which is the only way to see that a
model did the right thing rather than merely produce frames.

Configuration is environment-only — `REACTOR_API_KEY` / `REACTOR_JWT` /
`REACTOR_MODEL` / `REACTOR_API_URL` / `REACTOR_LOCAL` / `REACTOR_SECONDS` /
`REACTOR_SHOW` — and each example reads what it needs at the top of the file. See
the [examples README](https://github.com/reactor-team/reactor-client-sdks/blob/main/sdks/python/examples/README.md).

## Development

```bash
mise run lint:python     # ruff check + format
mise run test:python     # pytest
mise run build:wheel     # cargo build --release, then a wheel with it bundled
```

Tests that need the compiled library skip without it, so `pytest` is clean on a
fresh checkout. `mise run build:wheel` without one produces a pure-Python wheel
with a warning — fine for an editable install, not for a release.

### The native library

At import time it is resolved in three places, in order: `REACTOR_FFI_LIB`, then
next to the installed package (where the wheels put it), then `target/release/`
in an enclosing checkout. On a platform with no wheel, `cargo build -p
reactor-ffi --release` and an install from source is the whole story, and
`REACTOR_FFI_LIB` points the installed SDK at a local build.

`reactor_sdk.robot` uses a second library, `libreactor_robot`, which the same
wheels carry beside `libreactor_ffi`. It is resolved the same way, with
`REACTOR_ROBOT_LIB` first; build it with `cargo build -p reactor-robot-lib
--release`.

Rebuild it after pulling changes under `crates/`: a signature that moved in the
FFI but not in your build fails at the call rather than at load, so it looks like
a hang, not a version error.

See the repo-wide [`CONTRIBUTING.md`](https://github.com/reactor-team/reactor-client-sdks/blob/main/CONTRIBUTING.md) for the rest (DCO,
commit conventions, opening a PR).

## Documentation

The [full documentation](https://docs.reactor.inc/sdk-reference/using-the-sdk#python)
covers platform concepts and the other language SDKs.

## Building Alpine wheels

The release workflow uses PyPA's `musllinux_1_2` images and repairs the wheel
with `auditwheel`. Both the Rust library and its WebRTC/C++ dependencies must
be built for musl; retagging a glibc wheel is not sufficient. See
[the musllinux platform specification](https://packaging.python.org/en/latest/specifications/platform-compatibility-tags/#musllinux).

The SDK depends on `reactor-webrtc` 0.24.2, which supports musl and uses the
`webrtc-7907-a5ddff60-p13` native build. The musl jobs explicitly pin that native
release and require its `linux-musl-x64` and `linux-musl-arm64` assets.
Alpine wheels are available starting with SDK 1.5.0.

For local validation before publishing, mount a musl prebuilt into the builder
and set `REACTOR_WEBRTC_LIB_DIR` to its container path. The directory must carry
`lib/linux_libc` containing `musl`. For example, on an ARM64 host, from the SDK
repository root (use the `x86_64` builder and matching prebuilt on x86_64):

```bash
# PREBUILT points at the companion build's out/linux-musl-arm64-release/dist.
docker run --rm -v "$PWD:/io" -v "$PREBUILT:/prebuilt:ro" -w /io \
  -e REACTOR_WEBRTC_LIB_DIR=/prebuilt quay.io/pypa/musllinux_1_2_aarch64 \
  bash /io/scripts/build-musllinux-wheel.sh
docker run --rm -v "$PWD:/io:ro" -w /tmp python:3.10-alpine3.22 \
  sh /io/scripts/test-musllinux-wheel.sh
```

## License

Apache-2.0 — see [`LICENSE`](https://github.com/reactor-team/reactor-client-sdks/blob/main/LICENSE).
