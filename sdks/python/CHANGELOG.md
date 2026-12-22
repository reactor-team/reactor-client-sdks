# Changelog

All notable changes to `reactor-sdk` are documented here. This file starts
after 1.2.0 — 1.2.0 and every release before it (1.0.0 through 1.2.0) predate
this file and aren't backfilled; see their GitHub release notes instead.

The format follows [Keep a Changelog](https://keepachangelog.com/en/1.0.0/);
versioning follows [Semantic Versioning](https://semver.org/).

## [Unreleased]

### Added

- `reactor_sdk.robot.Robot.on_episode(callback)` hears each episode boundary
  of the session, whoever started or ended the episode: an `Episode` when one
  starts, with its task, seed and metadata, and an `EpisodeEnded` when one
  ends. Before, a robot knew only the episodes it started itself, so it could
  not set the scene for an episode an operator or an evaluation script
  started. Each boundary is heard once, in order with the actions. The native
  library adds `reactor_robot_on_episode`. Experimental, as the rest of
  `reactor_sdk.robot`.
- `reactor_sdk.robot.Operator.send_command(command, data)` sends the model's
  commands from the operator's own connection, and returns the model's reply,
  or None when it answered with no message. `Operator.commands` lists the
  commands the model's `joined` gives the operator's role, without `join`. A command the role
  may not send raises the new `CommandNotAllowedError`, and nothing is sent.
  With these, an operator sets a policy's inputs (`set_<field>`), calls its
  events and pauses it (`set_policy_enabled`) without a second `Reactor`
  connection. Experimental, as the rest of `reactor_sdk.robot`.
- `reactor_sdk.robot.Operator.on_frame(callback)` hands over every frame of
  the watched outputs as it arrives: the camera's name and a `ViewFrame` with
  the capture stamp its metadata carries, to show the live cameras. It holds
  only the newest frame of each track that the callback has not had, so a slow
  callback sees fewer frames, not older ones. Before, an operator got a
  camera's frames only inside the actions, one per step. Experimental, as the
  rest of `reactor_sdk.robot`.

### Changed

- `reactor_sdk.robot` uses a second native library, `libreactor_robot`. The
  robot's and the operator's functions (`reactor_robot_*`,
  `reactor_operator_*`, `reactor_capture_*` and `reactor_episode_run_*`) moved
  there from `libreactor_ffi`, with the same names and signatures. The wheel
  carries both libraries, so an installed SDK needs no change. Strings that
  `libreactor_robot` returns are released with its own
  `reactor_robot_free_string`, not with `reactor_free_string`. Set
  `REACTOR_ROBOT_LIB` to load `libreactor_robot` from another path, as
  `REACTOR_FFI_LIB` does for `libreactor_ffi`. A local build makes it with
  `cargo build -p reactor-robot-lib --release`.
- `libreactor_ffi` reports C ABI version 6 (`REACTOR_ABI_VERSION`), up from 5,
  because the robot's and the operator's functions are no longer in it. The
  SDK refuses a `libreactor_ffi` that reports another version, so a library
  loaded with `REACTOR_FFI_LIB` must be built from the same release. A C
  program that called those functions from `libreactor_ffi` must include
  `reactor_robot.h` and link `libreactor_robot` instead.
- `ViewFrame.capture_time_us` is `int | None`: `on_frame` gives None for a
  frame with no stamp. Frames inside `OperatorActions` always have one.
- `Operator.episodes()` and `Robot.run_episodes()` run in `libreactor_robot`,
  so every binding gets the same rules. `episodes()` takes the episodes and
  their actions from the library's stream (`reactor_operator_episodes`),
  which groups the actions of each episode, holds up to `maxsize` of them,
  drops the oldest when full, and closes an episode at its end, at the next
  start or when the stream or the operator closes. The stream also holds up
  to `maxsize` episodes not yet taken: when one more starts, the oldest one
  not taken, which has always ended already, is discarded with its actions.
  `run_episodes()` runs its loop in the library (`reactor_robot_episodes_run`)
  and calls `before_each` on the caller's thread; what `before_each` raises
  stops the loop and is raised as before. The signatures and the results do not change. A negative
  `max_steps` is now refused before the first `before_each`, not after the
  first episode started; and `close()` from another thread between two
  episodes raises `NotConnectedError`, as it already did during one, instead
  of `RuntimeError`.

### Fixed

- An `Operator` joins a step's actions to the frame of their capture also when
  the frame arrives after the actions, as it does with a policy that answers
  in a few milliseconds: the video is slower than the data channel. Before,
  such actions came with the camera in `missing`, step after step. Now the
  operator holds actions until each watched view has shown their frame, or a
  later one, which means the frame never comes; what the model sent after
  them waits behind them, in order. No timeout: a view no longer watched, a
  disconnect or a lost session hand over what waits at once. Up to 64 events
  are held: past that, the oldest held actions go with their camera in
  `missing`, so a view that stops showing frames holds no more.

## [1.17.0] - 2026-12-17

### Changed

- The WebRTC engine moves from reactor-webrtc 0.32.0 to 0.36.0, and its
  libwebrtc from `webrtc-7907-a5ddff60-p15` to `webrtc-7907-a5ddff60-p18`,
  which is built with H.265's RTP packetizer and SDP negotiation.
- A received audio track now gives every 10 ms block while its remote sends,
  silence included, so a pause arrives at its true length. Before, all-zero
  blocks did not arrive: 2 s of silence between two sounds arrived as a few
  milliseconds. Code that treats each received audio frame as speech must look
  at the samples. When the remote stops sending, frames stop after about 1 s,
  as before.
- On macOS, `time_micros()` counts from the first time the process reads it,
  starting at about one hour, instead of from the machine's boot. Only the
  difference between two readings taken in one process means anything. A
  capture time taken from another clock, such as `time.monotonic()`, no longer
  matches it: stamp frames from `time_micros()`. Linux and Windows are
  unchanged.

## [1.16.1] - 2026-12-11

### Fixed

- **A robot that plays its chunks itself waited forever on a policy that waits
  for the robot.** A policy declared with `trigger = "executed"` takes its next
  observation only once the robot reports the chunk before. `execute` sent that
  report, but a robot that plays its chunks itself, as a simulator stepping
  through each chunk or a controller handed the whole chunk does, had no way to
  send it: against such a policy it got one chunk and then waited. It now
  reports with `robot.executed(rows)`, the rows it played from the chunk's
  first row on, once the chunk is done; it returns the chunk's step. A robot
  whose chunks `execute` plays is refused, as `execute` reports them already.
  The native library exports it as `reactor_robot_executed`.

## [1.16.0] - 2026-12-10

### Added

- **`reactor_sdk.robot`, the robot SDK. Experimental.** It
  connects a robot to a robot policy, a model built on reactor-runtime's
  `ReactorRobotApp`, and needs reactor-runtime 3.14.0 or later. It is
  experimental: its API, and the wire messages of the models it talks to, may
  change in a minor release.
- **Captures with one stamp.** `robot.capture()` reads one stamp from the
  robot's monotonic clock (`reactor_sdk.robot.now_us()`); the capture's frames and
  state go out under it, the model pairs them by it, and every `Actions` names
  the stamp of the capture it answers. `robot.send(capture)` returns a future
  of that capture's actions, and `robot.send_observation()` sends frames and
  state in one call.
- **Streamed and stepped sessions.** `Robot(mode="streamed")`, the default,
  sends frames as video and the state as `observe` messages; `mode="stepped"`
  sends each capture as one step request, one in flight and one waiting, and
  fills a model's history window with the frames of the captures it replaced.
- **Operators.** A `Robot` joins its session as `robot`. An `Operator` joins
  it as `operator`, watches the cameras' views (`operator.watch()`), and
  receives each step's actions joined to the frames of the capture the step
  observed (`OperatorActions`, each frame a `ViewFrame` with its capture
  stamp).
- **Episodes.** `robot.episode(task=..., seed=..., metadata=...)`, and
  `start_episode()` / `end_episode()` with a `result` (`"success"`,
  `"failure"` or `"aborted"`) and a `detail`; a chunk of another episode never
  reaches the robot. `run_episode()` and `run_episodes()` run episodes for an
  evaluation, up to `max_steps` each, and return an `EpisodeSummary` for each.
  An `Operator` starts and ends episodes too, hears them with `on_episode()`,
  and iterates over them with their actions (`operator.episodes()`).
- **Results.** `robot.episode_steps(id)` reads back what each step of an
  episode did, and `robot.record_episode(id, path)` copies it to disk, for the
  `reactor-robot export` command-line tool to turn into a LeRobot dataset or an
  MCAP file.
- **`reactor_sdk.robot.Robot` runs the robot's loop.** `robot.camera(name, reader)`
  and `robot.state(reader)` register what to read, as calls or decorators, and
  `robot.run()` (or `start()` and `stop()`) ticks at `hz` without drift, one
  stamp per tick, every reader in parallel within half a period; Ctrl-C stops it.
  `Robot(model, hz=..., cameras={...}, state=..., on_actions=...)` does it all in
  one call, and `@robot.on_actions` works as a decorator. A camera with a reader
  that the model does not declare, or the robot does not publish, fails
  `connect()` with `UnknownCameraError`. `run_stats` tells what the run did.
- **`robot.set(**fields)`** sets the model's fields with their `set_<field>`
  commands at every connect, and at once while connected.
- **`robot.execute(cb)`** plays each row of a chunk when it is due on the
  robot's clock and reports the rows played to the model; **`robot.on_hold(cb)`**
  hears once per hold why the robot has no fresh actions, with
  `Robot(action_timeout_ms=...)` for how long it waits for a chunk.
- **A robot reconnects on its own** after losing its session: it holds, retries
  with a backoff, joins, sets its fields and publishes its cameras again, while
  its run goes on. `robot.on_connection(cb)` follows each step;
  `Robot(reconnect=False)` turns it off, and a mapping tunes the backoff.

## [1.15.0] - 2026-11-19

### Added

- **`StepResult.data`**: what the model returned for the step besides its
  media, as bytes — the bytes it returned as they are, or a dict it returned
  encoded as JSON (`json.loads(result.data)`). It arrives with the step's
  frames, so a model whose output is data alone (an action chunk, a score)
  needs no output track. `None` when the model returned none, `b""` when it
  returned empty data.
- **Encoded step frames**: a stepped session carries its video frames encoded
  both ways, H.264 first by default, and `step()` results stay RGB arrays.
  `Reactor.set_codec_preference(codecs, track=None)` chooses the codecs
  (`"h264"`, `"vp9"`, `"av1"`, `"vp8"`), most preferred first, for the session
  or one track; `[]` turns encoding off, `None` restores the default. It takes
  effect on the next connection. `Reactor.step_frame_encodings` says what each
  track negotiated. An output track whose stream the client can no longer
  decode is paused and resumed, and the runtime starts it again at a
  keyframe.

### Fixed

- Closing a session that sends video no longer risks aborting the process
  with `Check failed: 0 == pthread_join(*handle_, nullptr) (0 vs. 35)` on
  Linux and Windows. It could happen when the video sender closed while a
  frame was still being handed back to it. From reactor-webrtc 0.27.0.
- TURN over TLS (`turns:` servers) works with a Let's Encrypt certificate,
  which most TURN servers have. libwebrtc checked the server against a list of
  roots from 2023 with no ISRG root, so the TLS handshake failed, and on a
  network that allows only TCP 443 the connection failed with it. A chain that
  list refuses is now checked against the Mozilla roots. From reactor-webrtc
  0.28.0.
- A model that declares no tracks can be connected to. Its session leaves the
  `tracks` key out of its capabilities, which the SDK required, so `connect()`
  failed to read the session; it now reads as a session with no tracks, and a
  stepped session connects over its data channels alone. Connecting to a
  model without tracks needs this release or later (1.14.0 and earlier fail).

## [1.14.0] - 2026-11-05

### Added

- **`Reactor(max_message_size=...)`** sets the largest data-channel message
  the client declares and accepts, from 256 KiB to 1 GiB. A stepped session
  returns each step's result in one message, so a model that raises its own
  limit (`runtime.webrtc.max_message_size` in its `reactor.yaml`) can return
  steps larger than 64 MiB. A connection carries the smaller of the two sides'
  limits.
- **Client stats carry the same metrics as the JS SDK's**: `concealed_samples`
  and `total_samples_received` on a received audio track, `frames_encoded` on
  a sent video track, and `jitter_ms` on a sent track, the jitter the far end
  reports once its first receiver report arrives. They come from
  reactor-webrtc 0.26.0.

### Changed

- The WebRTC engine moves from reactor-webrtc 0.24.2 to 0.26.0, on the same
  libwebrtc (`webrtc-7907-a5ddff60-p13`).
- The client declares and accepts data-channel messages of up to 256 MiB by
  default, up from 64 MiB. A connection carries the smaller of the two sides'
  limits, so against a runtime that keeps 64 MiB nothing changes. The memory
  for a message is only taken as it arrives.

### Fixed

- A session that closed before it was ready failed `connect()` with only
  "session entered terminal state Closed". The error now also names why the
  platform ended the session, when the platform recorded it: for example
  `Closed (START_REFUSED): generation 'stepped' needs a model that runs the
  default ReactorApp step loop ...` for a stepped connect to a model that
  cannot step. The error code is still `SESSION_TERMINAL`.
- A step's `media` no longer pushes part of itself before refusing a later
  encoded frame: a `width`, `height` or `capture_time_us` out of the C ABI's
  range, which ctypes would have wrapped, is now refused with the rest of the
  frame's checks, before any frame is pushed.
- A step whose encoded frames lost their keyframe to the one-message budget
  raises `StepRefusedError` naming the track, before anything is sent, instead
  of a refusal from the runtime that the frames do not decode.
- Same-session `reconnect()` could time out after 30 s ("transport readiness
  did not complete") on high-latency links. Each ICE candidate was POSTed to
  the coordinator inline in the peer-event pump, so a reconnect's candidate
  burst (dozens of candidates, one round trip each) held the connection's
  readiness events queued behind it past the connect timeout. Candidates now
  flush from a dedicated background task.

## [1.13.0] - 2026-10-23

### Added

- Encoded video in a step. `Reactor.step(media={"webcam": [EncodedFrame(...)]})`
  and `Track.push_encoded_frame(data, width=..., height=...)` send H.264 access
  units as they are, and the runtime decodes them before the step runs, so the
  model reads RGB frames as for a raw push. A track's frames of one step go in
  decode order, starting at a keyframe; a step whose frames do not decode raises
  `StepRefusedError`. `media` takes raw RGB arrays too, and is checked whole
  before any of it is pushed: a bad track or frame anywhere in it raises and
  leaves the step buffer as it was. Needs a `libreactor_ffi` with
  `reactor_push_step_encoded_video_frame`.

## [1.12.1] - 2026-10-23

### Changed

- The WebRTC engine moves from reactor-webrtc 0.24.1 to 0.24.2, on libwebrtc
  `webrtc-7907-a5ddff60-p13`. It does less work per SCTP packet, and a chunked
  data-channel frame reaches libwebrtc in one trip to the network thread
  instead of three, so commands leave sooner.
- The musl wheels build on the matching native release, `p13`.

## [1.12.0] - 2026-10-22

### Added

- Stepped generation. `Reactor(..., generation="stepped")` asks for a session
  that generates one step at a time, and `await reactor.step(state=...,
  commands=[...])` runs one and returns a `StepResult`: per output track, the
  frames it produced, each readable as a numpy array (`frame.array`) with its
  metadata and capture time; `elapsed`, the seconds the step's `generate()`
  took (or the time the model reported for the step); `files`, the extra files
  the model kept with the step (`StepFile`: name, content type, size); and
  `error`, set when the step ran but the model reported it failed — such a
  step returns, it does not raise. Both arguments of `step()` are optional.
  `Track.push_frame` buffers into the next step in such a session, and
  `clear_step_inputs()` drops buffered frames. The buffer holds at most one
  data-channel message's worth of frame bytes, dropping the oldest frames
  across tracks when pushes outpace steps; a push to a track the session does
  not take as input is dropped with a warning. A step refused before it goes
  out keeps its buffered frames; past that they belong to the step whatever
  its outcome, including one too large to send, and none carry over. Each
  output track carries its `rate` (frames per second for video, samples per
  second for audio; 0.0 when the runtime did not say).
  New errors:
  `GenerationModeMismatchError` (the runtime did not start the session stepped),
  `DataChannelChunkingRequiredError` (the data channel did not negotiate
  chunking, which a stepped session needs), `StepRefusedError`,
  `StepNotReadyError` (the session cannot take a step yet; the step did not
  run), `StepCommandFailedError` (a state key or command failed; the step did
  not run), `StepSessionEndedError` (the session ended before the result came;
  whether the step ran is unknown), `StepResultTooLargeError`,
  `UnsupportedFrameEncodingError`.
  Needs a `libreactor_ffi` with `reactor_create_with_options`.
- Client stats now report where each command sent with `send_command` spends
  its time, stage by stage. On the way out: `ffi_parse`, `spawn`, `build` and
  `encode` in the SDK, then the data channel's `enqueue`, `queue_wait` and
  `send`, and `stall` when the channel's buffer was full. On the way back:
  `reassembly`, then `reply_decode`, `delivery` and `ffi_return` until your
  call returns. Each reading carries the stages' time and command count since
  the previous reading. Nothing changes in the public API.
- Client stats now name the encoder and decoder each video track runs, and
  whether it is the hardware one.

### Changed

- The WebRTC engine moves to reactor-webrtc 0.24.1.

## [1.11.0] - 2026-10-14

### Added

- Client stats now report where each video frame spends its time, stage by
  stage: `submit` (from `Track.push_frame` until the frame enters the engine),
  `encode_wait`, `encode`, `packetize` and `pacer` on the way out, and
  `jitter_buffer`, `decode` and `delivery` (until the frame reaches your
  handler) on the way in. Each reading carries the stages' time and frame
  count since the previous reading. Nothing changes in the public API.
- Client stats now describe what the client runs on: SDK and version,
  operating system and version, CPU architecture and device model.

## [1.10.0] - 2026-10-13

### Added

- `fetch_jwt(..., sessions=[...])` mints a token bound to sessions that already
  exist. Without `models` and `max_sessions`, the token can act only on those
  sessions and cannot create new ones.

### Fixed

- `connect(session_id=...)` on a client given an `api_key` no longer fails
  with 403. The client now mints a token bound to the session it adopts.
  Before, the token it minted could not reach that session.
- Command replies no longer stall for 100–600 ms every five minutes. The
  client gathered ICE candidates continually, so libwebrtc regathered on failed
  networks every five minutes, and the client waited on posting each new
  candidate to the coordinator before it delivered the next reply. The client
  now gathers candidates once, as browsers do.

## [1.9.0] - 2026-10-08

### Added

- `Reactor(..., auto_resume_tracks=...)` chooses whether the SDK resumes every receive-only track when
  it connects and reconnects. It defaults to on, which is what the SDK always
  did, so nothing changes unless you turn it off. The JS SDK already had it.

### Fixed

- A connection no longer loses every command and message it sends when the
  runtime negotiates data-channel chunking. A channel that opened while the
  session description was still being applied could decide it was not chunked
  while the runtime's end of it was, and from then on nothing sent on it
  arrived, with no error on either side. Both ends now always agree. Requires
  reactor-webrtc 0.22.1.

## [1.8.0] - 2026-10-06

### Added

- While connected, the SDK reports its own view of connection quality to the
  runtime every 5 seconds over the control channel: one reading per track
  (audio and video, sent and received) with bitrate, packet loss, jitter,
  frame rate and size, keyframe requests and similar values, plus
  connection-wide readings such as the available bandwidth estimate,
  round-trip time and time to connect. It runs on its own timer, needs no
  configuration, and doesn't change `get_stats()`. A runtime that doesn't read these
  reports ignores them.

### Fixed

- Per-frame metadata stays on the frame it was sent with. When a frame was
  dropped before it was shown (a decode error, the wait for a keyframe, or a
  late frame), every later frame was handed its predecessor's metadata; it is
  now matched to the decoded frame itself. Requires reactor-webrtc 0.21.

## [1.7.0] - 2026-10-05

### Changed

- Commands larger than 256 KiB are sent instead of failing with
  `MESSAGE_TOO_LARGE`, up to 64 MiB, when the runtime negotiates data-channel
  chunking. The offer asks for it (`a=x-reactor-dc-chunking`); a runtime that
  does not answer it keeps today's 256 KiB limit, so nothing changes against
  one that has not been updated. Messages of every size also leave in fewer
  round trips (dcsctp's `max_burst` goes from 4 to 256). Requires
  reactor-webrtc 0.19.1.

## [1.6.0] - 2026-09-15

### Added

- Connection setup now asks for the two WARP opt-ins, SNAP
  (draft-hancke-tsvwg-snap) and SPED (draft-hancke-webrtc-sped), which together
  take up to three round trips off the time to the first frame. The SDK sends
  the offer, so it is the side that asks: the offer carries this side's SCTP
  INIT parameters, letting the data channel skip the cookie exchange, and the
  DTLS handshake rides inside the ICE binding requests instead of waiting for
  ICE to settle. A server that does not answer them negotiates the ordinary
  handshake, so nothing changes against one that has not been updated. Requires
  reactor-webrtc 0.18.

## [1.5.1] - 2026-09-10

### Fixed

- `Track.push_frame()` now preserves the PCM capture rate and channel count through
  the shared FFI instead of treating every buffer as 48 kHz mono. Supports
  8, 16, 24, 32, 44.1 and 48 kHz input in mono or stereo, with local WebRTC
  resampling. Arbitrary chunks are assembled into 10 ms blocks; format changes
  and disconnect discard partial blocks (REA-6193).
- Unsupported microphone formats are rejected before opening the device, and
  audio pushes reject PCM lengths that disagree with their sample metadata.

## [1.5.0] - 2026-09-09

### Added

- Linux Alpine (musl 1.2+) wheels for x86_64 and aarch64, with the native
  library bundled and tested in a clean Alpine container.

## [1.4.1] - 2026-09-09

### Fixed

- A `FileRef` nested inside `send_command()`'s `data` — an entry of a list, or
  a value of a dict — is now serialised as the upload reference the model reads
  (`upload_id`, `name`, `mime_type`, `size`). `json.dumps` previously raised
  `TypeError` on it, so a parameter taking several files needed a hand-written
  `{"upload_id": ...}` conversion. A top-level `FileRef` still travels beside
  the arguments as before.

## [1.4.0] - 2026-09-04

Minor rather than patch: `get_stats()` gains fields, and three it already had
**change meaning** — see Changed. Nothing was removed or renamed and no call
signature changed, so code written against 1.3.0 keeps working; what it reads
back for jitter, loss and the incoming bitrate is measured differently, and
matches what the JS SDK reports for the same connection.

### Added

- `get_stats()` now reports the four fields the JS SDK reported and this SDK
  could not: `candidate_type` (`"relay"` says the session is going through
  TURN), `available_incoming_bitrate_bps`, `available_outgoing_bitrate_bps` and
  `frames_per_second`. Plus `relay_protocol`, which the JS SDK does not report.

  Per-stream entries gained `kind` (`"audio"` / `"video"`) and the video frame
  counters; send streams gained the far end's own report about us
  (`total_round_trip_time_s`, `fraction_lost`, `packets_lost`); candidate pairs
  gained `nominated`, `writable`, their own byte and packet totals, and the
  congestion controller's estimates.

  All of it came from `reactor-webrtc` 0.15 (REA-6019), which is what this
  release takes.

### Changed

- **`jitter_s` and `packet_loss_ratio` now come from the received video
  stream**, which is the stream the JS SDK reads — so the two SDKs report the
  same number for the same connection. They used to aggregate across every
  receive stream, because nothing said which one was video. An audio-only
  session still gets both, falling back to the streams there are, where the JS
  SDK reports nothing.

- **The bitrates are now measured on the candidate pair carrying the media**
  (nominated and succeeded), again
  matching the JS SDK: they cover everything that pair carried, RTCP and data
  channel included, where before they summed RTP payload and read slightly low.
  A consequence: they are empty until ICE has nominated a pair.

- **`rtt_ms` comes from that same pair** rather than from the
  highest-priority succeeded one, which was an inference standing in for the
  flag the engine now reports.

### Fixed

- An outbound stream's `round_trip_time_s` was always `0.0`. libwebrtc moved the
  send path's RTT into the receiver's RTCP report about us in M7907 and nothing
  followed it; `reactor-webrtc` 0.15 does.

- A send stream's `packets_sent` and `retransmitted_packets_sent` were 32-bit
  and wrapped after ~4.3 billion packets — about seven weeks at a thousand a
  second — after which a cumulative counter appeared to go backwards. Both are
  64-bit now, as are the candidate pair's.

## [1.3.0] - 2026-09-04

### Added

- `Reactor.get_stats()` — a statistics snapshot for the live connection: RTT,
  jitter, packet loss, bitrates, and the WebRTC engine's own per-stream
  counters (`inbound`, `outbound`, `candidate_pairs`), as frozen
  `ConnectionStats` / `InboundStream` / `OutboundStream` / `CandidatePair`
  objects.

  The two measured bitrates are derived against the previous call, so the first
  call after connecting reports `None` for them, as does a call made less than
  200 ms after the last one. A field the engine has not measured yet is `None`,
  never zero — no RTT yet is not a zero-latency link. Raises
  `InvalidStateError` unless the session is ready.

  Four fields the JS SDK reports are absent — `candidateType`,
  `availableIncomingBitrate`, `availableOutgoingBitrate` and
  `framesPerSecond` — because they are missing at the WebRTC engine rather than
  dropped on the way. See REA-6019.

### Fixed

- `Reactor.close()` now settles any operation still in flight (e.g. a
  `send_command()` whose reply hadn't arrived yet) with an `AbortedError`,
  instead of leaving the caller's `await` hung for the life of the process.
  `disconnect()` was never affected — only the synchronous `close()` path.
