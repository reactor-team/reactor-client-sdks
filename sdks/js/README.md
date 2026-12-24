# Reactor JS SDK

[![npm version](https://img.shields.io/npm/v/@reactor-team/js-sdk)](https://www.npmjs.com/package/@reactor-team/js-sdk)
[![build](https://img.shields.io/github/actions/workflow/status/reactor-team/reactor-client-sdks/ci.yml?branch=main)](https://github.com/reactor-team/reactor-client-sdks/actions)
[![License: Apache-2.0](https://img.shields.io/badge/license-Apache--2.0-blue.svg)](https://github.com/reactor-team/reactor-client-sdks/blob/main/LICENSE)

Build real-time AI video apps in JavaScript or TypeScript with the [Reactor](https://reactor.inc)
browser SDK. Connect over WebRTC, send commands to steer
the model, and receive media tracks and events.

The SDK ships a React API (`ReactorProvider`,
`ReactorView`, `useReactor`, …) for browser apps, and an imperative `Reactor` class for
everything else running in a browser context — Electron, a game engine's webview, and so on.

Full reference and guides live at **[docs.reactor.inc](https://docs.reactor.inc)**.

## What you can build

Use `@reactor-team/js-sdk` to connect to a model by name and send commands directly.
For TypeScript methods and events specific to one model, install its typed package instead.
Each package below includes this SDK as a dependency.

| Task | Model and reference | Typed npm package |
| --- | --- | --- |
| Explore a world with WASD and the arrow keys | [LingBot World 2](https://docs.reactor.inc/model-api-reference/lingbot-world-2/overview) (`reactor/lingbot-world-2`) | [`@reactor-models/lingbot-world-2`](https://www.npmjs.com/package/@reactor-models/lingbot-world-2) |
| Steer a live video stream with text prompts | [Helios](https://docs.reactor.inc/model-api-reference/helios/overview) (`reactor/helios`) | [`@reactor-models/helios`](https://www.npmjs.com/package/@reactor-models/helios) |
| Restyle a live webcam feed | [XMAX X2.2](https://docs.reactor.inc/model-api-reference/xmax-x2-2/overview) (`reactor/xmax-x2-2`) | [`@reactor-models/xmax-x2-2`](https://www.npmjs.com/package/@reactor-models/xmax-x2-2) |
| Talk to an avatar created from a photo | [Vidu S2-Avatar](https://docs.reactor.inc/model-api-reference/vidu-s2-avatar/overview) (`reactor/vidu-s2-avatar`) | [`@reactor-models/vidu-s2-avatar`](https://www.npmjs.com/package/@reactor-models/vidu-s2-avatar) |
| Queue video clips with synchronized audio | [FastH3](https://docs.reactor.inc/model-api-reference/fast-h3/overview) (`reactor/fast-h3`) | [`@reactor-models/fast-h3`](https://www.npmjs.com/package/@reactor-models/fast-h3) |

Browse the [model catalog](https://docs.reactor.inc/model-api-reference/overview).

## Install

```bash
npm install @reactor-team/js-sdk
```

No bundler configuration needed: the WebAssembly binding the SDK runs on
ships inside its own JavaScript module, fetched the first time a `Reactor`
connects rather than when the SDK is imported. Each release is
checked against Vite 6, 7 and 8 and Next.js 15 and 16 (webpack and
Turbopack), in both dev and production builds, except Next.js 15 with
Turbopack, checked in dev only since its production build is still beta.

If your page sets a Content Security Policy, its `script-src` needs
`'wasm-unsafe-eval'` for the binding to compile.

## Quickstart

Stream video from Helios with the base SDK. Add `<video autoplay muted playsinline></video>`
and `<button id="stop">Stop</button>` to your page. Have your server return a short-lived
token as `{ "jwt": "..." }` from `POST /api/token` as shown under [Authentication](#authentication).

```ts
import { Reactor } from "@reactor-team/js-sdk";

const video = document.querySelector("video")!;
const response = await fetch("/api/token", { method: "POST" });
if (!response.ok) throw new Error("Could not get a Reactor token");
const { jwt } = await response.json();
const reactor = new Reactor({ modelName: "reactor/helios", jwt });

reactor.on("trackReceived", (name, track) => {
  if (name === "main_video") video.srcObject = new MediaStream([track]);
});
reactor.on("error", (error) => console.error(error.code, error.message));
document.querySelector("#stop")!.addEventListener("click", () => reactor.disconnect());

await reactor.connect();
await reactor.sendCommand("set_prompt", { prompt: "A red fox in tall grass" });
await reactor.sendCommand("start");
```

See the [complete browser example](https://github.com/reactor-team/reactor-client-sdks/tree/main/sdks/js/examples/01-connect-and-receive)
for a working token server and controls.

The token can also be passed directly to `connect(jwt, options?)` instead of
the constructor.

## Authentication

Mint the JWT on your server so your API key never reaches the browser.
This token can create one Helios session and act only on that session.

```ts
// Inside your authenticated POST /api/token handler
const result = await fetch("https://api.reactor.inc/tokens", {
  method: "POST",
  headers: {
    "Reactor-API-Key": process.env.REACTOR_API_KEY!,
    "Content-Type": "application/json",
  },
  body: JSON.stringify({
    authorization_details: [
      {
        type: "session",
        resources: { models: { match: ["reactor/helios"] } },
        constraints: { max_sessions: 1 },
      },
    ],
  }),
});
if (!result.ok) return new Response(null, { status: result.status });
const { jwt } = await result.json();
return Response.json({ jwt });
```

See [Authentication](https://docs.reactor.inc/authentication) for the full request shape,
including `max_session_duration_seconds` and other constraints.

### Refreshing a token mid-session

A scoped token reaches only the sessions it created or was bound to. When a session outlives
its token, a fresh token minted the same way cannot reach it: uploads, reconnects, the session
delete and clip reads all return `403`. So the SDK tells the resolver what each request is for:

```ts
async function fetchToken({ sessionId }: JwtRequestContext = {}): Promise<string> {
  // ask your backend for a token, and pass sessionId along when it is set
}
```

`sessionId` is set for every request that targets an existing session and unset for session
creation. Keep returning the token that created the session until shortly before it expires.
Then mint a replacement bound to that session, which lets it act on the session and create
nothing else:

```ts
body: JSON.stringify({
  authorization_details: [
    {
      type: "session",
      resources: { models: { match: ["reactor/helios"] }, sessions: { bind: [sessionId] } },
    },
  ],
}),
```

Reactor only binds a session the API key owns, so the question your backend must answer is
whether *this* browser may hold a token for *that* session. The simplest answer is to create the
session on the backend and hand the browser `{ jwt, sessionId }` to adopt with
`connect(jwt, { sessionId })`: the backend then knows the owner. When the browser creates the
session itself, have it register the session id as soon as the SDK first names it to the
resolver, which is right after creation, with the token that created it; check that token
against `GET /sessions/{id}` (Reactor answers only for a token bound to it), and remember the
session for that browser. Registering only after `connect()` returns is too late when a slow
model keeps the connect open past the token's expiry. The bundled examples do exactly that in
`examples/shared/token-server.ts`.

## Events

`on(event, handler)` / `off(event, handler)` / `once(event, handler)`. The ones you'll reach
for most:

| Event | Payload |
| --- | --- |
| `statusChanged` | `ReactorStatus` |
| `error` | `ReactorError` |
| `message` | `ReactorMessage` from the model |
| `trackReceived` | a new media track from the model |

Full list — including `schemaReceived`, `capabilitiesReceived`, and `statsUpdate` — in
[Events](https://docs.reactor.inc/sdk-reference/events).

## Model schema and capabilities

```ts
reactor.getSchema();        // the model's command/webhook schema
reactor.getCapabilities();  // negotiated tracks and command set
```

Both arrive automatically after `connect()` — no request needed — via the getters above or the
matching `schemaReceived`/`capabilitiesReceived` events. See
[`getSchema()`](https://docs.reactor.inc/sdk-reference/reactor-class#getschema) and
[`Capabilities`](https://docs.reactor.inc/sdk-reference/types#capabilities) for the full shape.

## Stepped generation

A model that generates one step at a time — rather than streaming continuously — is driven
with `step()`. Create the client with `generation: "stepped"`; `connect()` fails with a
`GenerationModeMismatchError` when the runtime does not start the session that way.

```ts
import { Reactor, StepRefusedError, stepFrameToImageData } from "@reactor-team/js-sdk";

const reactor = new Reactor({ modelName: "my-stepped-model", generation: "stepped", jwt });
await reactor.connect();

// Input frames never travel over RTP in a stepped session: claim the input
// track and push frames through it; they reach the runtime ahead of the next step.
const camera = await reactor.publishTrack("camera");
await camera.pushFrame(canvasCtx.getImageData(0, 0, 640, 360));

try {
  const result = await reactor.step({
    state: { prompt: "a cat" },
    commands: [{ command: "jump", data: { height: 2 } }],
  });
  if (result.error) console.warn(`step ${result.step} failed:`, result.error);
  const frame = result.tracks.find((t) => t.track === "main_video")?.frames[0];
  if (frame) outputCtx.putImageData(stepFrameToImageData(frame), 0, 0);
} catch (error) {
  if (error instanceof StepRefusedError) console.warn("refused:", error.entry, error.message);
  else throw error;
}

// Every part of a step is optional: this one runs on the model's current state.
await reactor.step();
```

- `step({ state, commands })` sends `state`, `commands` and any frames still buffered in one
  request. The runtime applies them in order — each `state` key as the
  model's `set_<key>` command, then `commands`, then the frames — and then generates. A
  request that fails the runtime's check changes nothing. Past that check they are separate
  calls: a handler that fails does not undo the ones before it, and when the model's
  `process_input()` turns the step down, the state keys and commands stay applied, and its
  frames stay buffered on the model's input tracks, where the next step can read them. Don't
  resend them.
  `sendCommand()` outside a step still works and changes the state the next step uses. A file
  input goes in the way it does for a command: `uploadFile()` it, then put the `FileRef` in a
  command's `data` or a state value.
- It resolves with `{ step, tracks: [{ track, kind, rate, frames }], elapsed, files, error?, data? }`,
  `step` being the step's number in the session, counted from 1.
  `rate` is the rate a track's frames play at as the runtime reported it — frames per second
  for video, samples per second for audio, `0` when the runtime did not say. `elapsed` is the seconds the step's `generate()` took (or the time the model reported for
  the step); each frame has `dtype`, `shape`, typed-array `data` (`Uint8Array` RGB
  `(height, width, 3)` for video, `Int16Array` planar `(channels, samples)` for audio), and
  optional `metadata` / `captureTimeUs`. `files` lists `{ name, contentType, size }` for each
  file the model kept with the step; the bytes are served over HTTP from the session's step
  results (`GET /sessions/{id}/steps/{step}`), not carried in the result. `error` is set when
  the step ran and the model reported a failure — such a step resolves, it does not reject.
  `data` is a `Uint8Array` of what the model returned for the step besides its media, opaque
  to the SDK: the bytes it returned as they are, or a dict it returned encoded as JSON
  (`JSON.parse(new TextDecoder().decode(result.data))`). It arrives with the step's frames, so a
  model whose output is data alone needs no output track; it is absent when the model returned none.
- `publishTrack(name)` resolves with a handle whose `pushFrame(frame, { metadata?,
  captureTimeUs? })` hands a frame to the runtime (`reactor.pushFrame(name, frame)` does
  the same, for a track published on this connection). The handle stops working once the track
  is unpublished or its connection ends; publish again for a new one. It takes a `VideoFrame`, an `ImageData`, `{ data, width, height, format? }` raw
  `"rgba"`/`"rgb"`/`"bgra"` pixels, or `{ samples, sampleRate, channels? }` interleaved
  `Int16Array` PCM for an audio track. Pushes keep their order, and `step()` waits for every
  push called before it. A refused push rejects, so await it, or `.catch()` it in a frame loop.
  Once the session is ready, against a runtime that takes pushed frames, each push is sent at
  once over the data channel, ahead of any step after it, and one the channel cannot take is
  dropped and raised as an error event. A frame pushed before the session is ready, or to an
  older runtime, is buffered instead and sent with the next push or step. At most one
  message's worth of frames waits in that buffer: pushing faster than steps run drops the
  oldest frames, across tracks. `clearStepInputs()` drops whatever is waiting; frames already
  sent to the runtime are not recalled.
- The `MediaStreamTrack` argument of `publishTrack()` is optional in a stepped session and
  ignored there, with a console warning: no RTP is sent, frames go through `pushFrame()`. In
  a streamed session it is still required, and `publishTrack(name)` without one rejects with
  an `InvalidStateError`.
- Refusals are typed: `StepRefusedError` (`step_refused`: a request that fails the runtime's
  check changes nothing, while one the model's `process_input()` turns down keeps its state
  keys and commands applied and its frames buffered on the input tracks for the next step;
  `entry` names the part of the request at fault),
  `StepNotReadyError`
  (`step_not_ready`: the session cannot take a step yet, and the step did not run),
  `StepCommandFailedError` (`step_command_failed`: a state key or command failed, the calls
  before it stay applied, and the step did not run; `entry` names the call and
  `command_code` the code its handler raised), `StepSessionEndedError`
  (`step_session_ended`: the session ended before the step's result came back),
  `StepResultTooLargeError` (`step_result_too_large`), `UnsupportedFrameEncodingError`, and
  `MessageTooLargeError` when the request is too large to send. The frames buffered for a step
  belong to it: when its request cannot be sent, the step rejects and its frames are dropped
  from the SDK's local buffer with it, not kept for the next step. That buffer is not the
  runtime's input tracks: a step the model refuses was sent, and its frames stay there.
- A step's result travels in one data-channel message, whose limit is the smaller of the
  client's `maxMessageSize` option (default 64 MiB) and the runtime's, which is 64 MiB unless
  the model raises it in its `reactor.yaml` (`runtime.webrtc.max_message_size`). Raise
  `maxMessageSize` only for a model whose steps need it: a message is held whole in the tab's
  memory while it arrives.

### Encoded step frames

Video step frames travel encoded both ways when the browser and the runtime share a codec, so a
720p frame costs tens of KB rather than 2.7 MB. The SDK does it with WebCodecs: the frames you
push on an input track are encoded before they are sent, and the frames of an output track are
decoded before `step()` resolves. Your code still pushes and receives RGB; a result frame's
`encoding` names the codec it travelled in.

```ts
reactor.setCodecPreference(["vp9", "h264"]);               // VP9 when both ends have it
reactor.setCodecPreference([]);                            // raw frames
reactor.setCodecPreference(["av1"], { track: "main_video" });
await reactor.connect();
reactor.getStepFrameEncodings(); // { main_video: "av1", camera: "vp9" }
```

- The codecs are `"h264"`, `"vp9"`, `"av1"` and `"vp8"`; H.264 comes first by default. A list
  is an order, not a limit: the codecs it leaves out follow it, so a runtime without the
  preferred ones takes another. Of those, the ones this browser can encode (input tracks) or
  decode (output tracks), as `VideoEncoder.isConfigSupported` and
  `VideoDecoder.isConfigSupported` report, are offered, and the runtime takes per track the
  first it shares. A track they share no codec for, an audio track, and every track of a
  runtime without encoded step frames stay raw.
- `setCodecPreference()` can be called before `connect()` or during a session. It takes effect
  on the next connection or reconnect; the live connection keeps what it negotiated.
- Each track is one stream for the whole connection. A track's first frame on a connection is
  a keyframe, and so is the next one after the runtime could not decode the track's pushed
  frames. When an output track's decoder loses its stream, that step rejects with a
  `DecodeError`, and the SDK pauses and resumes that track so the runtime starts it again at a
  keyframe; its frames fail until that keyframe arrives.

### Encoded video you encode yourself

A step can also carry video you encoded yourself, its bytes as they are: one H.264 access unit
(Annex B), one VP8 or VP9 frame, or one AV1 temporal unit. The runtime decodes a track's
encoded frames as one stream, so the model reads RGB frames exactly as if they had been pushed
raw. Give the frames in decode order, starting at a keyframe. A WebCodecs `VideoEncoder`'s
chunks go in as they are; configure it for Annex B, as its default `avc` format is
length-prefixed:

```ts
import type { EncodedFrame } from "@reactor-team/js-sdk";

let gop: EncodedFrame[] = [];
const encoder = new VideoEncoder({
  output: (chunk) => {
    if (chunk.type === "key") gop = [];
    gop.push({ codec: "h264", data: chunk, width: 1280, height: 720 });
  },
  error: console.error,
});
encoder.configure({ codec: "avc1.42001f", width: 1280, height: 720, avc: { format: "annexb" } });

// ... encode frames, then send the ones from the last keyframe with the step:
const result = await reactor.step({ media: { camera: gop } });

// The same, pushed ahead of the step:
for (const frame of gop) await camera.pushEncodedFrame(frame);
await reactor.step();
```

- An `EncodedFrame` is `{ codec, data, width, height, metadata?, captureTimeUs?, keyframe? }`:
  `codec` one of `"h264"`, `"vp8"`, `"vp9"` or `"av1"`, `data` one frame as a `Uint8Array`, an
  `ArrayBuffer` or an `EncodedVideoChunk` (its bytes are copied out when pushed), `width` and
  `height` the frame it decodes to, and `keyframe` whether a decoder can start from it (read
  from a chunk's `type` when not given). `codec` is what tells it from a raw frame in `media`.
- `media` maps input track names to frames: `EncodedFrame`s, or anything `pushFrame()` takes.
  They go after the frames pushed to the same track since the previous step, and only once
  `state` and `commands` are known to be well formed and the session is ready, so a step
  refused for those leaves the buffer as it was. Each track must be published first. A bad
  track or frame anywhere in `media` fails the step before any of it is pushed, leaving the
  buffer as it was too. A session that leaves ready once the media is in has the step refused
  and keeps the frames for the next one, as pushed frames are. A push or step called after
  `step()` waits for it to take the buffer, so its frames go to the next step, not this one.
- `pushEncodedFrame()` rejects with an `InvalidStateError` outside a stepped session, on an
  audio or recvonly track, a track not published on this connection, empty data or a zero
  dimension. A frame already sent to the runtime that does not decode raises an
  `input_decode_failed` error event naming the track, whose next frame must then be a
  keyframe. A step whose buffered frames do not decode, or do not start at a keyframe, rejects
  with a `StepRefusedError` naming the frame in `entry`; a runtime that predates encoded frames
  refuses them the same way.

## Recording and clips

```ts
const clip = await reactor.requestClip(10); // last 10 seconds
await reactor.downloadClipAsFile(clip, "clip.mp4", { jwt: reactor.getJwtResolver() });
```

`jwt` takes a token or a resolver. A resolver is called before every poll of the manifest with
`{ sessionId: clip.sessionId }`, so a clip that takes a while to become ready still downloads
after the token that created the session has expired. The same goes for `getJwt` on
`<ClipPlayer>`, `<ClipDownloadButton>` and `useClipDownload`.

`requestClip()`/`requestRecording()`/`downloadClipAsFile()` live directly on `Reactor`, and the
same three are bound on the React store. For a preview or download button instead, drop in
`<ClipPlayer>`/`<ClipDownloadButton>`:

```tsx
import { ClipPlayer, ClipDownloadButton } from "@reactor-team/js-sdk";

<ClipPlayer clip={clip} getJwt={fetchToken} />
<ClipDownloadButton clip={clip} getJwt={fetchToken} filename="clip.mp4" />
```

Full API, playback details, and the `useClipDownload` hook: [Recordings](https://docs.reactor.inc/concepts/recordings).

## Stats and timings

```ts
reactor.on("statsUpdate", (stats) => console.log(stats.rtt, stats.packetLossRatio));
```

`getStats()`/`getConnectionTimings()` give you the same data on demand. Field list (RTT,
bitrate, jitter, handshake timing, ...) in [Types](https://docs.reactor.inc/sdk-reference/types#connectionstats).

## Errors

One class, `ReactorError`, for both the `error` event payload and a rejected call's error —
carries `code`, `message`, and `recoverable`. It's the base of a typed hierarchy, one subclass
per failure kind (`UnauthorizedError`, `RateLimitedError`, `NetworkError`, ...) — full list in
[Types](https://docs.reactor.inc/sdk-reference/types#reactorerror). `instanceof` and matching
`error.code` are equivalent:

```ts
import { ReactorError, UnauthorizedError } from "@reactor-team/js-sdk";

try {
  await reactor.connect();
} catch (error) {
  if (error instanceof UnauthorizedError) {
    await refreshToken();
  } else if (error instanceof ReactorError && error.recoverable) {
    await reactor.reconnect();
  }
  throw error;
}
```

## React

```tsx
import { ReactorProvider, ReactorView, useReactor } from "@reactor-team/js-sdk";

function App() {
  // A module-level fetchToken is stable across renders — see the note on
  // ReactorProvider below for why this matters.
  return (
    <ReactorProvider modelName="my-model" jwtToken={fetchToken}>
      <Status />
    </ReactorProvider>
  );
}

function Status() {
  const { status, sendCommand } = useReactor((s) => ({
    status: s.status,
    sendCommand: s.sendCommand,
  }));

  return (
    <div>
      <ReactorView className="w-full aspect-video" videoObjectFit="cover" />
      {status}
      <button onClick={() => sendCommand("set_image", { url: "..." })}>Send</button>
    </div>
  );
}
```

`react` is a peer dependency — install it yourself, matching your app's own version.

`ReactorProvider`'s props are live: changing `jwtToken`, `modelName`, or `connectOptions` tears
down the current connection and builds a fresh one. Pass a stable `jwtToken` (`useCallback`, or
hoist it outside the component) so an unrelated re-render doesn't reconnect you.

`useReactor(selector)` binds connection state (`status`, `lastError`, `lastMessage`, `tracks`, ...)
and the common actions (`connect`, `sendCommand`, `publish`, `requestClip`, ...) — enough for most
components. For anything else — schema, capabilities, stats, track lookups, the raw event
emitter — `useReactor((s) => s.internal.reactor)` gets you the underlying `Reactor` instance.
Full field list: [React hooks](https://docs.reactor.inc/sdk-reference/react-hooks).

## Typed model SDKs

For models with a published typed SDK, prefer [`@reactor-models/<name>`](https://www.npmjs.com/org/reactor-models).
It provides typed commands, messages, and hooks for that model. Use this base SDK when the model doesn't have a typed package yet, or when
you want to stay model-agnostic. See [Typed model SDKs](https://docs.reactor.inc/sdk-reference/typed-model-sdk).

## API surface

| Surface | Where it lives |
| --- | --- |
| `Reactor` | [Reactor class](https://docs.reactor.inc/sdk-reference/reactor-class) |
| `<ReactorProvider>`, `<ReactorView>`, `<WebcamStream>` | [React components](https://docs.reactor.inc/sdk-reference/react-components) |
| `useReactor`, `useReactorMessage`, `useReactorInternalMessage`, `useStats` | [React hooks](https://docs.reactor.inc/sdk-reference/react-hooks) |
| `<ClipPlayer>`, `<ClipDownloadButton>`, `useClipDownload` | [Recordings](https://docs.reactor.inc/concepts/recordings) |
| `ReactorError` and its subclasses, `Clip`, `Capabilities`, `ConnectionStats`, ... | [Types](https://docs.reactor.inc/sdk-reference/types) |

## Development

```bash
mise run install:js   # npm install
mise run lint:js      # eslint + tsc --noEmit
mise run build:js     # tsup -> dist/, then copies reactor-wasm's pkg/ into dist/wasm, binary inlined
mise run test:js      # vitest — pure-JS unit tests against a mocked ReactorClient, no wasm build needed
mise run test:js:consumer-tests  # the packed SDK in real Vite/Next.js apps, in a real browser — see consumer-tests/README.md
```

`build:js` fails fast with a clear message if `crates/reactor-wasm/pkg`
doesn't exist yet — run `mise run build:wasm` first.

See the repo-wide [`CONTRIBUTING.md`](../../CONTRIBUTING.md) for the rest
(DCO, commit conventions, opening a PR).

## Documentation

The [full documentation](https://docs.reactor.inc/sdk-reference/using-the-sdk)
covers platform concepts and the other language SDKs. See
[`CHANGELOG.md`](./CHANGELOG.md) for what changed release to release.

## License

Apache-2.0 — see [`LICENSE`](../../LICENSE).
