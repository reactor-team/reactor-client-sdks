# Changelog

All notable changes to the Reactor C++ SDK (`reactor-sdk`) are documented
here.

The format follows [Keep a Changelog](https://keepachangelog.com/en/1.0.0/);
versioning follows [Semantic Versioning](https://semver.org/).

## [Unreleased]

## [2.9.0] - 2026-12-17

### Changed

- The WebRTC engine moves from reactor-webrtc 0.31.0 to 0.36.0, and its
  libwebrtc from `webrtc-7907-a5ddff60-p14` to `webrtc-7907-a5ddff60-p18`,
  which is built with H.265's RTP packetizer and SDP negotiation.
- A received audio track now gives every 10 ms block while its remote sends,
  silence included, so a pause arrives at its true length. Before, all-zero
  blocks did not arrive: 2 s of silence between two sounds arrived as a few
  milliseconds. Code that treats each received audio frame as speech must look
  at the samples. When the remote stops sending, frames stop after about 1 s,
  as before.
- On macOS, `reactor::time_micros()` counts from the first time the process
  reads it, starting at about one hour, instead of from the machine's boot.
  Only the difference between two readings taken in one process means anything.
  A capture time taken from another clock, such as `std::chrono::steady_clock`,
  no longer matches it: stamp frames from `reactor::time_micros()`. Linux and
  Windows are unchanged.

## [2.8.0] - 2026-11-19

### Added

- Data with a step's result. `StepResult::data`, a
  `std::optional<std::vector<std::uint8_t>>`, holds what the model returned for
  the step besides its media: the bytes it returned as they are, or a dict
  encoded as JSON, for the caller to decode. It arrives with the step's frames,
  so a model whose output is data alone needs no output track. Empty when the
  model returned none, or with a runtime that does not send it.
- Encoded step frames. A stepped session now carries its video step frames
  encoded between the client and the runtime, H.264 first by default (then
  VP9, AV1, VP8), where it carried them raw. Step results still arrive as
  decoded RGB frames, and `push_frame` takes what it always took.
  `client.set_codec_preference({"vp9", "h264"})` chooses the codecs, most
  preferred first, for every track or, with a track name, for one;
  `set_codec_preference({})` turns encoding off, so every frame travels raw,
  and `set_codec_preference(std::nullopt)` goes back to the default. An
  unknown name throws `BadRequestError`. It is callable before `connect()` or
  during a session, is kept across reconnects, and takes effect on the next
  connection or `reconnect()`. `client.step_frame_encodings()` maps each track
  to how its step frames travel on this connection (`"raw"`, `"h264"`,
  `"vp8"`, `"vp9"` or `"av1"`), and `StepFrame::encoding` says the same per
  frame. An output track whose stream the client can no longer decode is
  paused and resumed, and the runtime starts it again at a keyframe. Needs a
  `libreactor_ffi` with `reactor_set_codec_preference`.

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
  model without tracks needs this release or later (2.7.0 and earlier fail).

## [2.7.0] - 2026-10-23

### Added

- Encoded video in a step. `client.step(state, commands, media)` takes a step's
  own input frames by track name, a `reactor::StepMedia` of
  `reactor::EncodedFrame` (one H.264 access unit, Annex B, with the width and
  height it decodes to, `codec` defaulting to `reactor::VideoCodec::H264`, and
  optional `user_data` and `capture_time_us`), `reactor::RawVideoFrame` (BGRA or
  RGB, as `push_frame` takes it) or `reactor::RawAudioFrame` (interleaved PCM,
  for an audio track). `Track::push_encoded_frame(data, width, height)`
  buffers one ahead of the step. The runtime decodes a track's encoded frames
  before the step runs, so the model reads RGB frames as for a raw push. A
  track's frames of one step go in decode order, starting at a keyframe; a step
  whose frames do not decode fails with `StepRefusedError`. `media` is pushed
  after the frames already buffered, and only once the state, the commands and
  every frame of `media` are well formed, so a bad track or frame anywhere in it
  fails the step before any of its media is pushed. Encoded frames take stepped
  sessions and published sendonly video tracks only, and need a `libreactor_ffi`
  with `reactor_push_step_encoded_video_frame`.
- RGB frames. `Track::push_frame(pixels, reactor::PixelFormat::Rgb, width,
  height)` takes `width * height * 3` bytes of R, G, B and converts them to
  BGRA, opaque, before the push, as the Python SDK does with an RGB array.

- **`Options::max_message_size`** sets the largest data-channel message the
  client declares and accepts, from 256 KiB to 1 GiB. A stepped session
  returns each step's result in one message, so a model that raises its own
  limit can return steps larger than 64 MiB. A connection carries the smaller
  of the two sides' limits.

- **Client stats carry the same metrics as the JS SDK's**: `concealed_samples`
  and `total_samples_received` on a received audio track, `frames_encoded` on
  a sent video track, and `jitter_ms` on a sent track, the jitter the far end
  reports once its first receiver report arrives. They come from
  reactor-webrtc 0.26.0.

### Changed

- The client declares and accepts data-channel messages of up to 256 MiB, up
  from 64 MiB, so a model that raises its own limit
  (`runtime.webrtc.max_message_size` in its `reactor.yaml`) can return steps
  larger than 64 MiB. A connection carries the smaller of the two sides'
  limits, so against a runtime that keeps 64 MiB nothing changes. The memory
  for a message is only taken as it arrives.

### Fixed

- A session that closed before it was ready failed `connect()` with only
  "session entered terminal state Closed". The error now also names why the
  platform ended the session, when the platform recorded it: for example
  `Closed (START_REFUSED): generation 'stepped' needs a model that runs the
  default ReactorApp step loop ...` for a stepped connect to a model that
  cannot step. The error code is still `SESSION_TERMINAL`.

- Same-session `reconnect()` could time out after 30 s ("transport readiness
  did not complete") on high-latency links. Each ICE candidate was POSTed to
  the coordinator inline in the peer-event pump, so a reconnect's candidate
  burst (dozens of candidates, one round trip each) held the connection's
  readiness events queued behind it past the connect timeout. Candidates now
  flush from a dedicated background task.

## [2.6.0] - 2026-10-23

### Added

- Stepped generation. `Options::generation = reactor::Generation::Stepped` asks
  for a session that generates one step at a time, and
  `client.step(state, commands)` runs one and resolves with a `StepResult`: per
  output track, its rate (frames or samples per second, 0 when the runtime did
  not say) and the frames it produced, each with its bytes, dtype, shape,
  metadata and capture time, copied out of the native library once and owned by
  the result; `elapsed`, the seconds the step's `generate()` took (or the
  time the model reported for the step); `files`, the name, content type and
  size of each file the model kept with the step, whose bytes are on
  `GET /sessions/{id}/steps/{index}`; and `error`, set when the step ran but the
  model reported a failure, which resolves rather than throws. `step()` takes no
  arguments to run the model on its current state. `Track::push_frame` buffers
  into the next step in such a session, up to one data-channel message's worth
  of frame bytes (the oldest go first); a frame for a track the session does not
  take as input is dropped with a warning. The frames buffered when a step goes
  out go with it whatever its outcome, including a step too large to send.
  `clear_step_inputs()` drops buffered frames, and
  `Options::step_timeout_seconds` bounds a step. A
  runtime that does not start the session stepped fails `connect()` with
  `GenerationModeMismatchError`; a step can fail with `StepRefusedError`,
  `StepNotReadyError` (the session cannot take a step yet; the step did not
  run), `StepCommandFailedError` (a state key or command handler failed; the
  step did not run), `StepSessionEndedError` (the session ended before the
  result was sent), `StepResultTooLargeError` or
  `UnsupportedFrameEncodingError`. Needs a
  `libreactor_ffi` with `reactor_create_with_options`.
- Client stats now report where each command spends its time, stage by
  stage, on the way out (the SDK's own stages, then the data channel's
  `enqueue`, `queue_wait`, `send` and `stall`) and on the way back
  (`reassembly`, then the SDK's), each reading carrying the stages' time and
  command count since the previous one. They also name the encoder and decoder
  each video track runs, and whether it is the hardware one. Nothing changes in
  the public API.

### Changed

- The WebRTC engine moves from reactor-webrtc 0.22.1 to 0.24.2, on libwebrtc
  `webrtc-7907-a5ddff60-p13`. It does less work per SCTP packet, and a chunked
  data-channel frame reaches libwebrtc in one trip to the network thread
  instead of three, so commands leave sooner.

## [2.5.0] - 2026-10-13

### Added

- `FetchJwtOptions::sessions` mints a token bound to sessions that already
  exist. Without `models` and `max_sessions`, the token can act only on those
  sessions and cannot create new ones.

### Fixed

- `connect()` with `ConnectOptions::session_id` on a client built with an
  `ApiKey` no longer fails with 403. The client now mints a token bound to the
  session it adopts. Before, the token it minted could not reach that session.
- Command replies no longer stall for 100–600 ms every five minutes. The
  client gathered ICE candidates continually, so libwebrtc regathered on failed
  networks every five minutes, and the client waited on posting each new
  candidate to the coordinator before it delivered the next reply. The client
  now gathers candidates once, as browsers do.

## [2.4.0] - 2026-10-08

### Added

- `Options.auto_resume_tracks` chooses whether the SDK resumes every receive-only track when
  it connects and reconnects. It defaults to on, which is what the SDK always
  did, so nothing changes unless you turn it off. The JS SDK already had it.

### Fixed

- A connection no longer loses every command and message it sends when the
  runtime negotiates data-channel chunking. A channel that opened while the
  session description was still being applied could decide it was not chunked
  while the runtime's end of it was, and from then on nothing sent on it
  arrived, with no error on either side. Both ends now always agree. Requires
  reactor-webrtc 0.22.1.

## [2.3.0] - 2026-10-06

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

## [2.2.0] - 2026-10-05

### Changed

- Commands larger than 256 KiB are sent instead of failing with
  `MESSAGE_TOO_LARGE`, up to 64 MiB, when the runtime negotiates data-channel
  chunking. The offer asks for it (`a=x-reactor-dc-chunking`); a runtime that
  does not answer it keeps today's 256 KiB limit, so nothing changes against
  one that has not been updated. Messages of every size also leave in fewer
  round trips (dcsctp's `max_burst` goes from 4 to 256). Requires
  reactor-webrtc 0.19.1.

## [2.1.0] - 2026-09-15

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

## [2.0.2] - 2026-09-10

### Fixed

- `Track::push_frame()` now preserves the PCM capture rate and channel count through
  the shared FFI instead of treating every buffer as 48 kHz mono. Supports
  8, 16, 24, 32, 44.1 and 48 kHz input in mono or stereo, with local WebRTC
  resampling. Arbitrary chunks are assembled into 10 ms blocks; format changes
  and disconnect discard partial blocks (REA-6193).
- Unsupported capture rates and channel counts now raise a bad-request error
  in the SDK before reaching the FFI, instead of returning successfully while
  the native layer drops the audio.

## [2.0.1] - 2026-09-09

### Added

- `FileRef` converts to `Json` as the upload reference the model reads, so a
  parameter that takes several files is filled with
  `Json::array({first, second})` inside `send_command`'s arguments. A single
  file is still named in the `uploads` map as before.

## [2.0.0] - 2026-09-08

### Changed

- **Breaking:** audio tracks now use `on_frame` with an `AudioFrame` handler and
  `push_frame` with `Samples`. Removed `on_audio` and `push_audio`; the overload
  must match the track's kind, just as for video.
- `pause()` and `resume()` now reject sendonly tracks for both audio and video.
- Local connections select localhost when using the default API URL, preserve
  custom URLs, and skip API-key exchange, matching Python.

### Added

- Independent `fetch_jwt()` with model scope, session limits and token expiry.
- `on_capabilities_received()` and `on_session_id_changed()` subscriptions.
- A constructor taking a model and `Options` for connections without credentials.

## [1.0.0] - 2026-09-04

The first release of the SDK, so this entry is the surface itself rather than
a delta: nothing before it was published, and there is nothing to upgrade
from.

A C++17 client for real-time generative video models over WebRTC, built on
`libreactor_ffi` — the same Rust core the Python SDK binds, so the two agree
on the protocol, the error codes and what a failure means.

### Added

- **Sessions.** `Reactor{model, ApiKey}` or `Reactor{model, Jwt}`, then
  `connect()`, `reconnect()` and `disconnect()`. Async calls return
  `std::future` and failures arrive as exceptions from `.get()`, so a caller
  can catch a specific one or a whole class of them. `status()`,
  `session_id()` and `on_status()` say where the session is.

- **Commands.** `send_command()` resolves to the model's own reply, so a
  command can be read and acted on rather than fire-and-forgotten.
  `request_schema()` returns what the model declares it accepts, and
  `upload_file()` / `upload_bytes()` hand the platform a file to pass into a
  command by reference, so the bytes cross the wire once.

- **Multiple connections on one session.** `connect({.session_id = …})`
  attaches to a session that already exists instead of creating one;
  `connection_id` adopts a connection a backend registered for it.

- **Tracks, asked for by name.** `client.track("main_video")`, with
  `client.tracks()` and its `with_kind` / `with_direction` filters for
  discovering what a session declared. `on_frame()` delivers BGRA video and
  `on_audio()` interleaved int16 PCM, inline on the library's delivery thread,
  and blocking in a handler *is* the backpressure, and the FFI then keeps the
  newest video frame rather than growing a queue. `pause()` and `resume()`
  stop and restart generation on a track.

- **Frame metadata.** Every incoming frame carries a trailer beside the
  pixels: `frame_id`, the capture `timestamp_us`, and the `user_data` the
  model tagged it with.

- **Sending media.** `publish()` puts a sender behind an input slot, then
  `push_frame()` and `push_audio()` feed it. Tracks are synchronised by
  sharing a capture time, so `time_micros()` is read once per produced moment
  and stamped on each of them; `unpublish()` needs no round trip.

- **Events on a thread the SDK owns.** Control events run one at a time, so a
  handler never runs on a library thread and never races another handler. A
  host with a loop of its own takes them through `Options::executor`, and
  futures are never settled through it, so `connect().get()` on that same loop
  cannot deadlock. Every subscription is RAII: hold the `Subscription` for as
  long as the handler should live, or `detach()` it.

- **Real audio devices**, opt-in through a `reactor::sdk_audio` target of its
  own: `Speaker` plays a received track and reports `dropped_ms()` and
  `under_runs()` separately, because a device slower than the stream and a
  stream slower than the device are different problems. The core stays pinned
  to the synthetic audio module, so nothing on the mandatory path can open a
  device.

- **Recordings.** `request_clip(seconds)` and `request_recording()` return a
  `Clip` once the platform accepts the request; `download()` is the call that
  waits, and what bounds it is the session still being alive rather than a
  number of seconds — pass `DownloadOptions::ready_timeout_seconds` for a
  wall-clock bound anyway.

- **Bandwidth control.** `set_bitrate()` on the session sets the connection's
  budget — the one that lifts WebRTC's 2.5 Mbps video default — and on a track
  caps that track. The bounds outlive a reconnect.

- **Connection statistics.** `get_stats()` reports RTT, jitter, loss, the two
  measured bitrates and `candidate_type` (`"relay"` says the session is going
  through TURN), plus the engine's own per-stream `inbound`, `outbound` and
  `candidate_pairs`. The shared fields are measured the way the JS SDK
  measures them — the same candidate pair, the one carrying media, and the
  same video stream — so the two SDKs report the same number for the same
  connection. An empty `std::optional` means the engine has not measured that
  field yet, which is not zero.

- **Errors as types.** One `reactor::ReactorError` base and seventeen
  subclasses over the codes the core defines, and the same type is what a
  failed call throws *and* what `on_error()` delivers. `recoverable()` is the
  property to branch on when the specific code does not matter; codes are
  open-ended, so a command the model refuses arrives on `ReactorError` itself
  with `code()` set to the model's own.

- **Refusals where the native layer would no-op.** Pushing into a track that
  does not exist, or that points the other way, or that was never published
  reaches the FFI, finds nothing to do, and returns — leaving a caller pushing
  at 30fps into nothing. Each of those throws instead, with the fix in the
  message, as does a pixel buffer that is not `width * height * 4` and
  anything attempted after the session leaves `Ready`.

- **Prebuilt archives for five platforms**: Linux x86_64 and aarch64 (glibc
  2.34+), macOS arm64 (11+) and x86_64 (13+), and Windows x86_64. Each is an
  install tree — the headers, `libreactor_sdk`, a CMake package config, and
  `libreactor_ffi` beside them — so `find_package(reactor-sdk)` and one linked
  target carry the include paths, the C++17 requirement, `nlohmann_json` and
  the native library. Every platform's floor is verified at release time
  rather than promised.
