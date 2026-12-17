# Changelog

All notable changes to `@reactor-team/js-sdk` are documented here. This file
starts at 3.0.0 — earlier releases (0.1.0 through 2.13.0, this SDK's initial
build-out against `reactor-wasm`) predate this file and aren't backfilled.

The format follows [Keep a Changelog](https://keepachangelog.com/en/1.0.0/);
versioning follows [Semantic Versioning](https://semver.org/).

## [Unreleased]

### Added

- Streams, experimental. `reactor.openStream(track)` returns an `InputStream`
  on an input track: `write()` sends a piece at once, in what `pushFrame()`
  takes for the track's kind (`Int16Array` PCM from 8 to 192 kHz with 1 to 8
  channels, or a picture), `end()` ends it and `close()` releases it. Writes
  keep their place among pushes and steps. The model reads each frame tagged
  with the stream's id, then an end frame. Needs reactor-runtime 3.13.0 or
  later and no `publishTrack()`.
- `StreamRefusedError`, the class for the runtime's `stream_refused` code: the
  runtime (3.13.0 or later) refused a stream on an input track. Experimental.
  `TrackCapability` gains `streams`, true on each input track of a runtime
  that takes streams.

## [3.5.0]

### Added

- Encoded step frames on WebCodecs. A stepped session's video frames travel
  encoded both ways when the browser and the runtime share a codec (H.264
  first by default, then VP9, AV1 and VP8, as `VideoEncoder` /
  `VideoDecoder.isConfigSupported` report them): pushed frames are encoded
  before they are sent, and result frames are decoded before `step()`
  resolves, so callers still push and receive RGB. Each track is one stream
  for the connection: its first frame on a connection is a keyframe, and so
  is the next one after the runtime could not decode its pushed frames. A
  result whose decoder lost its stream rejects with `DecodeError`, and the
  SDK pauses and resumes that track so the runtime starts it again at a
  keyframe.
- `setCodecPreference(codecs, { track? })` chooses the codecs, or with `[]`
  turns encoding off; it applies on the next connection or reconnect.
  `getStepFrameEncodings()` says what the connection negotiated per track.
- `EncodedFrame` takes `"vp8"`, `"vp9"` and `"av1"` besides `"h264"`, and a
  `keyframe` mark (read from an `EncodedVideoChunk`'s `type` when not given).

- `StepResult.data`: a `Uint8Array` of what the model returned for the step
  besides its media, opaque to the SDK (a dict the model returned arrives
  encoded as JSON; decoding it is up to the caller). It arrives with the
  step's frames, so a model whose output is data alone needs no output track.
  Absent when the model returned none.

### Changed

- `pushFrame()` and `pushEncodedFrame()` send a frame to the runtime at once
  once the session is ready, on the same ordered channel as the commands and
  steps, rather than holding it for the next `step()`; a runtime older than
  3.11.8 still gets them with the step.

### Fixed

- A model that declares no tracks can be connected to. Its session leaves the
  `tracks` key out of its capabilities, which the SDK required, so `connect()`
  failed to read the session; it now reads as a session with no tracks, and a
  stepped session connects over its data channels alone. Connecting to a
  model without tracks needs this release or later (3.4.0 and earlier fail).

## [3.4.0]

### Added

- Encoded video in a step. `step({ media: { camera: [{ codec: "h264", data,
  width, height }] } })` and `pushEncodedFrame(track, frame)` (also on the
  handle `publishTrack()` resolves with) send H.264 access units (Annex B) as
  they are, and the runtime decodes them before the step runs, so the model
  reads RGB frames as for a raw push. `data` is a `Uint8Array`, an
  `ArrayBuffer`, or a WebCodecs `EncodedVideoChunk`; `width` and `height` are
  the frame it decodes to. A track's frames of one step go in decode order,
  starting at a keyframe; a step whose frames do not decode rejects with
  `StepRefusedError`. `media` takes what `pushFrame()` takes too, and its
  frames go after the ones already pushed to the track, once `state` and
  `commands` are known to be well formed and the session ready, so a step
  refused for those pushes none of them, nor does one with a bad track or
  frame anywhere in `media`. A push or step called after `step()` waits for
  it to take the buffer, so its frames go to the next step. An encoded
  frame's extras are read when the call is made. New types `EncodedFrame` and
  `EncodedVideoCodec`.

- **`maxMessageSize`** in the `Reactor` options sets the largest data-channel
  message the client declares and accepts, from 256 KiB to 1 GiB. A stepped
  session returns each step's result in one message, so a model that raises
  its own limit (`runtime.webrtc.max_message_size` in its `reactor.yaml`) can
  return steps larger than 64 MiB to a page that raises its limit too. The
  default stays 64 MiB: a message is held whole in the tab's memory while it
  arrives.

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

## [3.3.0]

### Added

- Stepped generation. `new Reactor({ generation: "stepped" })` asks the runtime
  to start a session that generates one step at a time, and `connect()` fails
  with the new `GenerationModeMismatchError` when it does not. `step({ state,
  commands })` runs one step — every argument optional, so `step()` runs on the
  model's current state — and resolves with `step`, the step's number in the
  session, and its output per track (frame data
  as typed arrays, and `rate`, the frames or samples per second the runtime
  reported for the track, 0 when it did not say), `elapsed` (the seconds the
  step's `generate()` took, or the time the model reported for the step), `files` (`{ name, contentType, size }`
  for each file the model kept with the step, fetched over HTTP from the
  session's step results) and `error`, set when the step ran but the model
  reported a failure; such a step resolves rather than rejects.
  `pushFrame(track, frame)` buffers a `VideoFrame`, `ImageData`, raw RGB(A)
  pixels or `Int16Array` PCM for the next step, on a track published with
  `publishTrack(track)` on this connection, which carries them in its own
  request — a stepped session's input never uses RTP. At most one message's
  worth of pushed frames waits for a step; pushing faster than steps run drops
  the oldest. A step's frames belong to it: when its request cannot be sent
  (`MessageTooLargeError` among the reasons), they are dropped with it.
  `clearStepInputs()` drops whatever is waiting.
  `stepFrameToImageData()` turns a video frame into something a canvas draws.
  Refusals are typed: `StepRefusedError`, the new `StepNotReadyError` (the
  session cannot take a step yet; the step did not run),
  `StepCommandFailedError`, `StepSessionEndedError`,
  `StepResultTooLargeError`, `UnsupportedFrameEncodingError`. A refused step
  changed nothing; `ReactorError.entry` names the part of the request at
  fault, and `ReactorError.command_code` the code a failing step call's
  handler raised.
- `publishTrack()` resolves with a `PublishedTrack` handle, whose
  `pushFrame(frame)` feeds that track in a stepped session. Its
  `MediaStreamTrack` argument is now optional: a stepped session ignores one
  passed there, with a console warning, and sends no RTP. A streamed session
  still requires it and rejects `publishTrack(name)` without one with an
  `InvalidStateError`.

### Changed

- The data-channel framing moves to reactor-webrtc-dc-chunking 0.24.2, in step
  with the native SDKs' engine.

## [3.2.0]

### Fixed

- The SDK now loads in Vite apps, in both the dev server and production
  builds. Previously `connect()` failed with "reactor-wasm failed to load"
  because Vite moved the SDK's code away from the WebAssembly binding it
  loads. The binding now ships inside its own JavaScript module, so it no
  longer depends on how a bundler handles a separate asset file and needs no
  bundler configuration. It is still only fetched on the first `connect()`.
- A binding that fails to load now says why in the error message (for
  example, a Content Security Policy without `'wasm-unsafe-eval'`), instead
  of always suggesting a rebuild.

### Added

- `ReactorError` keeps the error it wraps as `cause`, when there is one.
- A `jwt` resolver now receives a `JwtRequestContext`, `{ sessionId }`, on
  every call: the session the request is for, or none for session creation.
  A resolver that mints a replacement token mid-session can bind it to that
  session with `resources.sessions.bind`, which is the only way a fresh token
  reaches a session it did not create. Resolvers that ignore the argument
  keep working.
- `fetchPlaylist()`, `downloadClipAsFile()`, `ClipPlayer`, `ClipDownloadButton`
  and `useClipDownload` accept a resolver for `jwt`/`getJwt` and call it
  before every manifest poll with the clip's session, so a long `202` wait
  can cross a token refresh. An abort also ends the wait on the resolver.
  `FetchPlaylistOptions.sessionId` names the session for a resolver;
  `downloadClipAsFile()` fills it from the clip.
- The examples' token route accepts `?session_id=` and mints a token bound
  to that session, but only for a browser that registered the session
  through the new `POST /api/session` route, which proves ownership against
  Reactor itself. The browser side is `sessionAuth()`, one instance per
  connection: its resolver keeps the creating token until shortly before it
  expires, registers the session as soon as the SDK names it, and asks for a
  bound one after.

### Changed

- `ClipPlayer` and `useClipDownload` no longer resolve the token once up
  front. They hand the manifest poll a resolver that reads the current
  `getJwt` on every attempt, so a rerender that swaps the prop during a
  `202` wait reaches the next poll.

## [3.1.0]

### Added

- While connected, the SDK reports the browser's own view of connection
  quality to the runtime every 5 seconds over the control channel: one reading
  per track (audio and video, sent and received) with bitrate, packet loss,
  jitter, frame rate and similar `getStats()` values, plus connection-wide
  readings such as the available bandwidth estimate and round-trip time. It
  runs on its own timer, needs no configuration, and doesn't change
  `getStats()` or `statsUpdate`. A runtime that doesn't read these reports
  ignores them.

### Changed

- Commands larger than 256 KiB are sent instead of failing with
  `MESSAGE_TOO_LARGE`, up to 64 MiB, when the runtime negotiates data-channel
  chunking. The offer asks for it (`a=x-reactor-dc-chunking`), and messages
  travel as 4 KiB frames, the size that measured best with the browser's own
  SCTP settings. A runtime that does not answer it keeps today's limit, so
  nothing changes against one that has not been updated.

### Fixed

- `getStats()` and `statsUpdate` read the connection's `rtt`,
  `availableOutgoingBitrate`, `availableIncomingBitrate` and bitrates from the
  candidate-pair the connection is actually using. When more than one pair was
  nominated (common with several local network interfaces), they could come
  from an idle pair: the bandwidth estimate missing and the bitrates near zero.

## [3.0.2]

### Fixed

- A `FileRef` nested inside `sendCommand()`'s `data` — an entry of a list, or a
  field of an object — is now serialized as the upload reference the model reads
  (`upload_id`, `name`, `mime_type`, `size`). It previously crossed the wire with
  the class's camelCase field names, which the model refused, so a parameter
  taking several files needed a hand-written `{ upload_id }` conversion. A
  top-level `FileRef` still travels beside the arguments as before.

## [3.0.1]

### Fixed

- `client_info.sdk_version`, sent to the coordinator on every session and
  signaling request, now defaults to this package's own published version
  instead of `reactor-wasm`'s underlying Rust crate version. Every prior
  release (3.0.0 included) reported the wasm build's internal crate version
  instead of its actual npm version — purely a coordinator-side
  observability gap, not a behavior change for callers. Still overridable
  via the constructor's `sdkVersion` option.

## [3.0.0]

A major bump, not a 2.x-compatible minor: two behavior changes from the
2.x line (the legacy `@reactor-team/js-sdk`, built directly on
`RTCPeerConnection`) are breaking, forced by moving onto `reactor-wasm`'s
binding over `reactor-core`.

### Breaking changes

- **`sendCommand()` now actually waits for the reply, and resolves with it.**
  In 2.x, `sendCommand()` was `async` but never awaited anything in its
  body — the returned promise resolved on the next microtask, roughly
  bytes-on-wire time, and the method resolved to `void`. It now awaits
  `reactor-core`'s correlated reply, bounded by `controlRequestTimeoutMs`
  (not infinite), and resolves with the reply payload. Code that awaits
  `sendCommand()` (or otherwise consumes its promise) now waits for the real
  round trip instead of resolving almost immediately; a caller that never
  awaited it in the first place still fires and moves on exactly as before.
- **`ReactorError` is a typed class hierarchy, not a plain object.** 2.x's
  `ReactorError` was a flat interface (`code`, `message`, `timestamp`,
  `recoverable`, `component: "api" | "gpu"`, `retryAfter`) with a small,
  hand-picked set of string codes per call site. It's now a class hierarchy
  (`UnauthorizedError`, `NotFoundError`, `RateLimitedError`, ...) keyed
  directly by `reactor-core`'s own canonical `code`, carrying `status`,
  `operation`, `retry_after_ms`, and `timestamp_ms` instead of `retryAfter`
  and `timestamp`. `component` is dropped outright — 2.x populated it
  locally per call site; `reactor-core` never reports it.

### Added

- `ReactorProviderProps` gained `modelTracks`, carried through to the
  underlying `Reactor` the same way `apiUrl`/`modelName`/`local` already
  were. This was a 2.x-parity gap: the vanilla `Reactor` constructor never
  lost the field, only the React provider's plumbing didn't pick it up.
- `useReactor(selector)`'s action bindings gained `requestClip`/
  `requestRecording`/`downloadClipAsFile`, matching `uploadFile`'s existing
  direct-delegation pattern. All three were store actions in 2.x too — this
  was a parity gap, not new API surface.
- Incoming data-channel (`message`) and control-channel (`runtimeMessage`)
  traffic is now logged via `console.debug` in development builds (detected
  from `process.env.NODE_ENV === 'development'`, as inlined by most
  bundlers — webpack, Next.js, Vite). Silent otherwise, including in
  production. This restores console visibility into wire traffic that was
  present, unconditionally, in the 2.x line.

### Changed

- **`sendCommand()`'s `data` parameter now accepts any object except a
  function** (on both `Reactor` and the React store's `sendCommand`
  action), instead of requiring `Record<string, unknown>`. A codegen'd or
  hand-written params `interface` never gets an implicit index signature
  from TypeScript, so passing one directly used to fail to compile —
  every such call site needed an `as Record<string, unknown>` cast.
