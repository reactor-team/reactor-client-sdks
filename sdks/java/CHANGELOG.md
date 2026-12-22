# Changelog

All notable changes to the Reactor Java SDK (`inc.reactor:reactor-sdk`) are
documented here. It starts empty, before there is anything to release, so the
habit exists before the pressure to skip it does.

The format follows [Keep a Changelog](https://keepachangelog.com/en/1.0.0/);
versioning follows [Semantic Versioning](https://semver.org/).

## [Unreleased]

### Changed

- The SDK speaks C ABI version 6 of `libreactor_ffi`, up from 5: the robot's
  and the operator's functions moved out of that library into
  `libreactor_robot`. The SDK binds none of them, but it refuses a library that
  reports another version, so a `libreactor_ffi` loaded from another path must
  be built from the same release.

## [1.6.0] - 2026-12-17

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
- On macOS, `timeMicros()` counts from the first time the process reads it,
  starting at about one hour, instead of from the machine's boot. Only the
  difference between two readings taken in one process means anything. A
  capture time taken from another clock, such as `System.nanoTime()`, no longer
  matches it: stamp frames from `timeMicros()`. Linux and Windows are
  unchanged.

## [1.5.0] - 2026-11-19

### Added

- Data with a step's result. `StepResult.data()` (`result.data` in Kotlin,
  a `ByteArray?`) is what the model returned for the step besides its media,
  opaque to the transport: the bytes it returned as they are, or a dict it
  returned encoded as JSON. It arrives in the same message as the step's
  frames, so a model whose output is data alone needs no output track.
  `null` when the model returned none, or when the native library predates
  the accessor.
- Encoded step frames. A stepped session's video step frames now travel
  between the client and the runtime encoded (H.264 by default, then VP9,
  AV1, VP8), and the native library encodes and decodes them, so frames are
  still pushed as BGRA or RGB and step results still carry decoded RGB.
  `Reactor.setCodecPreference(List<StepCodec>)` and
  `setCodecPreference(List<StepCodec>, String track)` (Kotlin:
  `setCodecPreference(codecs, track = null)`) choose the codecs, most
  preferred first: `null` goes back to the default, and an empty list for the
  whole session turns encoding off, so every frame travels raw. Callable
  before `connect()` or during a session; it takes effect on the next
  connection or reconnect. `Reactor.stepFrameEncodings()` (Kotlin:
  `stepFrameEncodings`) reports what each track negotiated on this
  connection: `"h264"`, `"vp9"`, `"av1"`, `"vp8"` or `"raw"`.
- An output track whose stream the client can no longer decode is paused and
  resumed, and the runtime starts it again at a keyframe.
- A native library that predates these still loads and steps:
  `setCodecPreference` fails with `InvalidStateException` naming the
  rebuild, and `stepFrameEncodings()` is empty.

### Changed

- **Breaking (source):** `StepResult` is a record with a sixth component,
  `data`, so a record pattern that deconstructs it with five components —
  `case StepResult(var step, var tracks, var elapsed, var files, var error)` —
  no longer compiles; add a sixth pattern (`var data`) for it. The
  five-argument constructor is kept, so code that builds a `StepResult` or
  calls its accessors compiles as before, and code compiled against 1.4.0
  still links. Because of the record pattern, the release that carries this
  is a major one (2.0.0).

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
  model without tracks needs this release or later (1.4.0 and earlier fail).

## [1.4.0] - 2026-10-23

### Added

- Encoded video in a step. `reactor.step(state, commands, media)` takes a
  step's own input frames by track name — `Map.of("webcam", List.of(
  EncodedFrame.h264(accessUnit, 1280, 720), ...))` — and
  `Track.pushEncodedFrame(data, width, height)` buffers one ahead of the step.
  Each `EncodedFrame` is one H.264 access unit (Annex B), sent as it is, with
  the size it decodes to, and optionally a tag and capture time
  (`EncodedFrame.builder`, `VideoCodec`). The runtime decodes a track's
  encoded frames before the step runs, so the model reads RGB frames as for a
  raw push. A track's frames of one step go in decode order, starting at a
  keyframe; a step whose frames do not decode fails with
  `StepRefusedException`. `media` takes raw frames too (`StepInput.video`,
  `StepInput.audio`), pushed after the frames already buffered and only once
  the state is well formed and the session ready; a bad track or frame
  anywhere in it fails the step before any of it is pushed, leaving the buffer
  as it was. The Kotlin facade has
  `ReactorTrack.pushEncodedFrame(...)` and `ReactorClient.step(media = ...)`.
  Needs a `libreactor_ffi` with `reactor_push_step_encoded_video_frame`; an
  older library still loads, and `pushEncodedFrame` fails saying to rebuild it.
- RGB frames. `Track.pushFrame(pixels, PixelFormat.RGB, width, height)` and
  `StepInput.video(pixels, PixelFormat.RGB, width, height)` take
  `width * height * 3` bytes of R, G, B and convert them to BGRA, opaque,
  before the push, as the Python SDK does with an RGB array. The Kotlin facade
  has `ReactorTrack.pushFrame(pixels, format, width, height)`.

- **`ReactorOptions.Builder.maxMessageSize(long)`** sets the largest
  data-channel message the client declares and accepts, from 256 KiB to 1 GiB.
  A stepped session returns each step's result in one message, so a model that
  raises its own limit can return steps larger than 64 MiB. A connection
  carries the smaller of the two sides' limits.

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

## [1.3.0] - 2026-10-23

### Added

- Stepped generation. `ReactorOptions.Builder.generation(Generation.STEPPED)`
  asks for a session that generates one step at a time, and
  `reactor.step(state, commands)` runs one and completes with a `StepResult`:
  per output track, its `rate()` (frames per second for video, samples per
  second for audio, 0 when the runtime did not say) and the frames it
  produced, each with its bytes (a read-only, little-endian `ByteBuffer` from
  `data()`, or a copy from `toByteArray()`), `dtype()`, `shape()`,
  `metadata()` and `captureTimeUs()`. Video comes back as `(height, width, 3)`
  `uint8` RGB and audio as `(channels, samples)` `int16`. `elapsed()` is the
  seconds the step's `generate()` took, or the time the model reported for the
  step. `files()` names the extra files the model kept with the step
  (`StepFile`: name, content type, size; fetch their bytes from the session's
  step results over HTTP), and `error()` is set when the step ran but the
  model reported a failure — such a step completes normally. A step fails with
  `StepRefusedException` when refused, the new `StepNotReadyException` when
  the session cannot take a step yet, `StepCommandFailedException` when a
  state key or command failed (none of these three ran),
  `StepSessionEndedException` when the session ended before its result came,
  and `StepResultTooLargeException` when its output does not fit in a message.
  `step()` takes no arguments too, running on the model's current state. The
  result is copied onto the heap once and the native one freed straight away,
  so it can be kept. `Track.pushFrame` buffers into the next step in such a
  session, up to one data-channel message's worth of frame bytes: pushing
  faster than steps run drops the oldest frames, across tracks, and a push to
  a track the session does not take as input is dropped with a warning. A
  step refused before it goes out keeps its buffered frames; past that they
  belong to it whatever its outcome — one that could not be sent,
  `MessageTooLargeException` included, drops them too, and nothing is resent.
  `clearStepInputs()` drops what is buffered now, and
  `stepTimeoutSeconds(...)` bounds a step (default 300 s). A frame handler on
  a stepped session's track is refused, since nothing streams there.
  `connect()` fails with `GenerationModeMismatchException` when the runtime
  does not start the session stepped, and with
  `DataChannelChunkingRequiredException` when the data channel did not
  negotiate chunking. The Kotlin facade gains `suspend fun
  step(...)`, `clearStepInputs()`, and `generation`.
- Client stats now report where each command spends its time, stage by
  stage, on the way out (the SDK's own stages, then the data channel's
  `enqueue`, `queue_wait`, `send` and `stall`) and on the way back
  (`reassembly`, then the SDK's), each reading carrying the stages' time and
  command count since the previous one. They also name the encoder and decoder
  each video track runs, and whether it is the hardware one. Nothing changes in
  the public API.

### Changed

- The SDK now binds the stepped-generation functions of `libreactor_ffi`
  (`reactor_create_with_options`, `reactor_step` and friends) at load, like
  every other symbol. The bundled natives carry them; a library supplied
  through `REACTOR_FFI_LIB` that predates them is refused at load, naming the
  missing symbol, instead of failing later.
- The WebRTC engine moves from reactor-webrtc 0.22.1 to 0.24.2, on libwebrtc
  `webrtc-7907-a5ddff60-p13`. It does less work per SCTP packet, and a chunked
  data-channel frame reaches libwebrtc in one trip to the network thread
  instead of three, so commands leave sooner.

## [1.2.1] - 2026-10-13

### Fixed

- `connect(sessionId, connectionId)` on a client built with
  `ReactorOptions.apiKey` no longer fails with 403. The client now mints a
  token bound to the session it adopts. Before, the token it minted could not
  reach that session. To mint a bound token yourself, pass
  `{"sessions": ["<id>"]}` as the options of `Reactor.fetchJwt`.
- Command replies no longer stall for 100–600 ms every five minutes. The
  client gathered ICE candidates continually, so libwebrtc regathered on failed
  networks every five minutes, and the client waited on posting each new
  candidate to the coordinator before it delivered the next reply. The client
  now gathers candidates once, as browsers do.

## [1.2.0] - 2026-10-08

### Added

- `ReactorOptions.Builder.autoResumeTracks(...)` chooses whether the SDK resumes every receive-only track when
  it connects and reconnects. It defaults to on, which is what the SDK always
  did, so nothing changes unless you turn it off. The JS SDK already had it.

### Fixed

- A connection no longer loses every command and message it sends when the
  runtime negotiates data-channel chunking. A channel that opened while the
  session description was still being applied could decide it was not chunked
  while the runtime's end of it was, and from then on nothing sent on it
  arrived, with no error on either side. Both ends now always agree. Requires
  reactor-webrtc 0.22.1.

## [1.1.1] - 2026-10-06

### Added

- While connected, the SDK reports its own view of connection quality to the
  runtime every 5 seconds over the control channel: one reading per track
  (audio and video, sent and received) with bitrate, packet loss, jitter,
  frame rate and size, keyframe requests and similar values, plus
  connection-wide readings such as the available bandwidth estimate,
  round-trip time and time to connect. It runs on its own timer, needs no
  configuration, and doesn't change `getStats()`. A runtime that doesn't read these
  reports ignores them.

### Fixed

- Per-frame metadata stays on the frame it was sent with. When a frame was
  dropped before it was shown (a decode error, the wait for a keyframe, or a
  late frame), every later frame was handed its predecessor's metadata; it is
  now matched to the decoded frame itself. Requires reactor-webrtc 0.21.

## [1.1.0] - 2026-10-05

### Added

- `ReactorOptions.apiKey`: hand the client a key and it exchanges one itself
  on `connect()`, scoped to the model it was built for — the shape Python,
  C++ and Swift have always had, where `Reactor.fetchJwt` was previously the
  only way in. A token you supply still wins, and is never re-minted over.
  Adopting a session by id mints an unscoped token instead, because a
  model-scoped one cannot reach a session it did not create.

### Changed

- Commands larger than 256 KiB are sent instead of failing with
  `MESSAGE_TOO_LARGE`, up to 64 MiB, when the runtime negotiates data-channel
  chunking. The offer asks for it (`a=x-reactor-dc-chunking`); a runtime that
  does not answer it keeps today's 256 KiB limit, so nothing changes against
  one that has not been updated. Messages of every size also leave in fewer
  round trips (dcsctp's `max_burst` goes from 4 to 256). Requires
  reactor-webrtc 0.19.1.

- The native client is now created on the first `connect()` rather than by
  `Reactor.open()`, because that is where the token it is handed is settled.
  A client that never connects allocates nothing; one that never connected
  and is closed destroys nothing. Nothing else about the lifetime moves —
  `close()` is still what ends a client, and still idempotent.
- Re-minting a token settles the operations the replaced client was
  carrying. `reactor_destroy` ends its right to call back, so those
  completions can no longer arrive, and a caller left holding one would wait
  for the life of the process.

## [1.0.0] - 2026-09-17

Initial release. Published to Maven Central as `inc.reactor:reactor-sdk`,
built on the [Foreign Function & Memory API][ffm] — no JNI, no JNA, and no
native code of its own. Requires JDK 22 or newer; runs on Linux (x86_64,
aarch64), macOS (arm64, x86_64) and Windows (x86_64). Every platform's
native library comes with it and the SDK loads the one it needs, so one
dependency line is the whole setup on Gradle and on Maven alike.

### Added

- `Reactor`: connect, disconnect, reconnect and close, with status and error
  events. Commands (`sendCommand`), the request/reply message channel, the
  model's request schema, session statistics, and file and byte uploads.
- `Track` / `TrackList`: publish, unpublish, pause and resume; receiving
  frames and the end-of-track trailer; `pushFrame` for a sendonly track and
  every refusal that goes with it — a name the session never declared, the
  wrong direction, a frame pushed before `publish()` or while paused, and
  raw bytes whose length does not match `width * height * 4`. One
  `onFrame`/`pushFrame` pair covers both media kinds, overloaded on
  `VideoFrame`/`AudioFrame`, matching Python, C++ and Swift.
- Recording: request a clip, watch it become ready, and download it. A
  download outlives the client that started it, as the FFI documents, and a
  client closed mid-download settles the caller's future rather than leaving
  it unresolved.
- Auth: exchange an API key for a session JWT.
- `JsonValue`, a sealed interface for the arbitrary payloads commands and
  messages carry. The SDK's public API depends on no JSON library, because
  Jackson's live 2.x/3.x split — different group IDs and different packages —
  makes embedding either one in a client library's API a choice imposed on
  every consumer.
- `reactor-sdk-audio`, optional: `Microphone` and `Speaker`. Nothing that
  opens audio hardware sits on the mandatory import path, so a server-side
  consumer never pulls in a capture device.
- `reactor-sdk-jackson`, optional: `JsonValue` ↔ Jackson `JsonNode`
  adapters, for consumers that already have Jackson on the classpath.
- `reactor-sdk-natives`: one jar carrying every platform's library, which
  `reactor-sdk` depends on, plus one classified jar per platform for a build
  that wants exactly one. One dependency line is enough on Gradle and on
  Maven — no plugin, no classifier, no profile — at the cost of about 50 MB.
- `reactor-sdk-kotlin`, optional: an idiomatic Kotlin facade over the same
  binding. `suspend` in place of every `CompletableFuture`, a `Flow` per
  control event, `CoroutineDispatcher.asReactorDispatcher()`, tracks as a
  plain `List<ReactorTrack>`, and a builder block for the options. It holds
  no native symbol — `scripts/check-abi-parity.py` fails the build if one
  appears there — so it cannot drift from the binding it forwards to.
  Frames stay a callback, deliberately; `videoFrames()` and `audioFrames()`
  exist for callers who want a flow anyway and say what that costs.
- Typed errors, one class per code in the shared hierarchy, each carrying
  `code`, `message`, `recoverable`, `status`, `operation` and
  `retryAfterMs`. Recoverability is derived from the code rather than stored
  per throw site, so no two SDKs can disagree about whether a failure is
  worth retrying. The same object is what `onError` delivers and what a
  failed call throws.
- `-sources` and `-javadoc` jars for every published jar coordinate, GPG
  signed. The Kotlin facade's `-javadoc` is rendered KDoc rather than an
  empty jar.

### Versioning

`reactor-sdk` and `reactor-sdk-kotlin` are versioned in lockstep: one version
number covers both, and a release of either publishes both. There is
therefore no supported-pairing table for anyone to work out, and no release
in which the facade lags the binding it forwards to.

[ffm]: https://docs.oracle.com/en/java/javase/22/core/foreign-function-and-memory-api.html
