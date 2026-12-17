# Reactor Java SDK

[![Maven Central: reactor-sdk](https://img.shields.io/maven-central/v/inc.reactor/reactor-sdk.svg?label=reactor-sdk)](https://central.sonatype.com/artifact/inc.reactor/reactor-sdk)
[![build](https://img.shields.io/github/actions/workflow/status/reactor-team/reactor-client-sdks/ci.yml?branch=main)](https://github.com/reactor-team/reactor-client-sdks/actions)
[![License: Apache-2.0](https://img.shields.io/badge/license-Apache--2.0-blue.svg)](https://github.com/reactor-team/reactor-client-sdks/blob/main/LICENSE)

A Reactor client for desktop JVM applications, bound to `libreactor_ffi`
through the [Foreign Function & Memory API][ffm] — no JNI, no JNA, and no
native code of its own.

## Requirements

| | |
| --- | --- |
| Minimum JDK | **22** — where the Foreign Function & Memory API stopped being a preview feature |
| Built and tested on | 22 and 25 LTS, on every CI run |
| Platforms | Linux x86_64/aarch64 (glibc 2.34+), macOS arm64 (11+) and x86_64 (13+), Windows x86_64 |

Java 21 and earlier cannot run this SDK: FFM is a preview feature there, and
`--enable-preview` is not a reasonable thing to ask of a consumer's production
build.

Android is **not** a target, and cannot be one: FFM does not exist there, so
this binding has nothing to call through. Android is served by its own SDK —
[`sdks/android`](../android/README.md), `inc.reactor:reactor-sdk-android` —
which reaches the same native core over JNI.

## Native access

Every call this SDK makes into the native library goes through a *restricted*
method. From JDK 24 the JVM warns on each one unless the module is granted
access, and a future release will refuse them outright. Consumers pass:

```
--enable-native-access=inc.reactor.sdk     # on the module path
--enable-native-access=ALL-UNNAMED         # on the classpath
```

The module declares itself as `inc.reactor.sdk` precisely so this can be
granted to one module rather than to everything.

## What gets published

One dependency line, on Gradle and on Maven alike, and nothing configured:

```kotlin
implementation("inc.reactor:reactor-sdk:1.0.0")
```

```xml
<dependency>
  <groupId>inc.reactor</groupId>
  <artifactId>reactor-sdk</artifactId>
  <version>1.0.0</version>
</dependency>
```

That pulls `reactor-sdk-natives`, one jar carrying every platform's library, and
the SDK loads the one this machine needs. No plugin, no classifier, no profile,
and nothing to change when the code runs somewhere else.

| Coordinate | What it carries |
| --- | --- |
| `reactor-sdk` | the binding, and a runtime dependency on the natives |
| `reactor-sdk-natives` | every platform's library — about 50 MB — plus one classified jar each |
| `reactor-sdk-audio` | optional microphone and speaker helpers |
| `reactor-sdk-jackson` | optional `JsonValue` / `JsonNode` adapters |
| `reactor-sdk-kotlin` | optional Kotlin facade: `suspend` functions and flows |

### If 50 MB is too much

A build that knows exactly what it runs on — a container image, usually — takes
the classifier it wants instead:

```kotlin
implementation("inc.reactor:reactor-sdk:1.0.0") {
    exclude(group = "inc.reactor", module = "reactor-sdk-natives")
}
runtimeOnly("inc.reactor:reactor-sdk-natives:1.0.0:macos-arm64")
```

The classifiers are `linux-x86_64`, `linux-aarch64`, `macos-arm64`,
`macos-x86_64` and `windows-x86_64`. Take the wrong one and the failure is loud
and immediate: the SDK names the platform it looked for and the three places it
looked.

This is opt-in, and it is the only part of the packaging you can get wrong —
which is why it is the second thing on this page rather than the first. An
earlier design tried to make Gradle pick the classifier for you from variant
attributes. It does not work: a plain JVM project requests no operating-system
or architecture attribute, so Gradle selects the ordinary runtime variant and no
native artifact arrives at all. Expressing those attributes in the consumer only
makes resolution ambiguous. Zero configuration through variants would require
every consumer to apply a plugin, which is not zero configuration.

## Authenticating

Two ways in, and which one you want depends on where the code runs.

```java
// On a machine you control: the client exchanges the key itself, on connect.
ReactorOptions.builder(apiUrl, "reactor/helios").apiKey(apiKey).build();

// Anywhere else: your backend holds the key and hands out tokens.
ReactorOptions.builder(apiUrl, "reactor/helios").jwt(jwt).build();
```

`apiKey` is the one to reach for when this SDK is the thing talking to the
platform. The token it mints is scoped to the model the options name, so a
token that escapes is worth sessions on that model rather than everything the
key can reach, and it is minted per connect rather than once for the life of
the process — which matters, because a token carries a session grant with a
capacity, and a session spends its slot for the life of the grant whether or
not you disconnect.

`jwt` is for a token minted elsewhere — by your own backend, through
`Reactor.fetchJwt`, or by whatever else owns the key. A token you supply is
yours: the SDK never replaces it, and never mints over it even if a key is
also set. Pass a key to a client you do not control and you have shipped the
key.

One case needs a different token, and the client mints it without being
asked. `connect(sessionId, connectionId)` adopts a session this client did not
create, and a model-scoped token cannot reach that session. So a client
holding a key mints a token bound to that session for that connect, and
rebuilds its native client with the new token. That token cannot create
sessions. To mint one yourself, pass `{"sessions": ["<id>"]}` as the options
of `Reactor.fetchJwt`.

## Stepped generation

A model that supports it can generate one step at a time instead of streaming.
Ask for it when creating the client, then call `step()`: the runtime applies the
state (each key as the model's `set_<key>` command), then the commands, then
any input frames the step carries, generates, and the step
completes with what the model produced on each output track. A request that
fails the runtime's check changes nothing. When the model's `process_input()`
turns the step down, the state keys and commands the step carried stay applied,
and its frames stay buffered on the model's input tracks, where the next step
can read them. Don't resend them. `StepRefusedException.entry()` names the part
at fault. A step whose call failed keeps the calls before it
(`StepCommandFailedException.entry()` and `commandCode()` name the call and the
code its handler raised). Every
part is optional: `step()` with no arguments runs on the model's current state,
and commands sent with `sendCommand` outside a step still change the state the
next step uses.

```java
try (Reactor reactor = Reactor.open(ReactorOptions.builder(apiUrl, "owner/model")
        .apiKey(apiKey)
        .generation(Generation.STEPPED)
        .build())) {
    reactor.connect().join();              // GenerationModeMismatchException if the runtime cannot

    Track camera = reactor.track("camera");
    camera.publish().join();
    camera.pushFrame(bgra, width, height); // reaches the runtime before the next step

    StepResult result = reactor.step(
                    JsonValue.object().put("prompt", "a red fox").build(),
                    List.of(StepCommand.of("advance", JsonValue.object().put("frames", 4).build())))
            .join();
    for (StepFrame frame : result.track("main_video").frames()) {
        frame.shape();                     // [height, width, 3], uint8 RGB
        frame.data();                      // read-only little-endian ByteBuffer
        frame.metadata();
        frame.captureTimeUs();
    }
    result.track("main_video").rate();     // frames per second (samples per second on audio); 0 if unspecified
    result.elapsed();                      // seconds the step's generate() took (or the model reported)
    result.error().ifPresent(why -> System.err.println("the model failed the step: " + why));
    for (StepFile file : result.files()) {  // named only; fetch bytes over HTTP
        System.out.println(file.name() + " " + file.contentType() + " " + file.size());
    }
    byte[] data = result.data();           // what the model returned besides its media; null if none
}
```

```kotlin
val result = client.step(
    state = JsonValue.`object`().put("prompt", "a red fox").build(),
    commands = listOf(StepCommand.of("advance")),
)
val bare = client.step()                    // no state, no commands
```

`Track.pushFrame` keeps its signature: in a stepped session the frame goes to
the runtime over the data channel instead of RTP, converted to `(height, width, 3)`
RGB. Once the session is ready, against a runtime that takes pushed frames, each
push is sent at once, ahead of any step after it, and one the channel cannot take
is dropped and raised as an error event. A frame pushed before the session is
ready, or to an older runtime, is buffered instead and sent with the next push or
step. Audio comes back as `(channels, samples)` `int16`, so `frame.data().asShortBuffer()`
reads the samples. A frame handler on a stepped session's track is refused,
because nothing streams there — the output is in the result.

A step refused before it goes out (outside a connected stepped session, or with
malformed arguments) keeps the buffered frames for the next step. Past that they
leave the SDK's local buffer with the step whatever its outcome: one that could
not be sent, `MessageTooLargeException` included, drops them too, and nothing is
resent. This is the SDK's buffer, not the runtime's input tracks: a step the
model refuses still leaves its frames there.
`clearStepInputs()` drops what is buffered now; frames already sent to the
runtime are not recalled. The buffer holds at most one data-channel message's
worth of frame bytes, so pushing faster than steps run drops the oldest frames,
across tracks. Once the session's tracks are known, a push to a track the
session does not take as input is dropped with a warning.

The result is copied onto the heap once, when the step completes, and the native
one is freed straight away: a `StepResult` holds no native memory and can be kept.

`result.files()` names the extra files the model kept with the step — empty when
it kept none or the result was not saved. The result does not carry their
bytes: fetch them over HTTP from the session's step results,
`GET /sessions/{id}/steps/{index}`, which lists each file with a download URL
(202 while they are not stored yet).

`result.data()` (`result.data`, a `ByteArray?`, in Kotlin) is what the model
returned for the step besides its media, opaque to the transport: the bytes it
returned as they are, or a dict it returned encoded as JSON, for you to decode.
It arrives in the same message as the step's frames, so a model whose output is
data alone needs no output track. It is `null` when the model returned no data
(or the native library predates it), and an empty array when it returned empty
data — the two are different results.

To pass a file into a step, upload it first (`uploadFile` / `uploadBytes`) and put
the reference in a command's arguments or in the value of an upload-typed state
field, exactly as for a normal command.

### Encoded video in a step

A step can carry video already encoded as H.264, its bytes as they are: much
smaller than raw pixels. The runtime decodes a track's encoded frames before the
step runs, so the model reads RGB frames exactly as if they had been pushed raw.
Give the frames of one step in decode order, starting at a keyframe — the access
units (Annex B) from the last keyframe to the frame the step is about:

```java
List<EncodedFrame> frames = window.stream()
        .map(accessUnit -> EncodedFrame.h264(accessUnit, 1280, 720))
        .toList();
StepResult result = reactor.step(null, List.of(), Map.of("webcam", frames)).join();

// The same, pushed ahead of the step:
for (byte[] accessUnit : window) {
    camera.pushEncodedFrame(accessUnit, 1280, 720);
}
StepResult same = reactor.step().join();
```

```kotlin
val result = client.step(media = mapOf("webcam" to window.map { EncodedFrame.h264(it, 1280, 720) }))
```

`width` and `height` are the frame each one decodes to; `EncodedFrame.builder(...)`
adds a tag (`userData`) and a capture time. A step's media takes raw frames too
(`StepInput.video(bgra, w, h)`, `StepInput.video(rgb, PixelFormat.RGB, w, h)`,
`StepInput.audio(pcm, rate, channels)`), and its
frames go after the ones pushed to the same track since the previous step. They
go all or nothing: none is pushed until the state is known to be well formed, the
session is ready and every frame has been checked, so a step refused for any of
those, a bad track or frame anywhere in its media included, leaves the buffer
untouched. A session that leaves ready once the media is in has the step refused
and keeps the frames for the next one, as buffered frames are. A frame already
sent to the runtime that does not decode raises an `input_decode_failed` error
event naming the track, whose next frame must then be a keyframe. A step whose
buffered frames do not decode, or that does not start at a keyframe, fails with `StepRefusedException`, naming the frame
in `entry()`; a runtime that predates encoded frames refuses them the same way.
Needs a `libreactor_ffi` that exports `reactor_push_step_encoded_video_frame`;
an older one still loads, and `pushEncodedFrame` says to rebuild it.

A step that ran but that the model reported as failed is not an exception: it
completes with `result.error()` saying why.

A step the runtime refuses fails with `StepRefusedException`; one the session
cannot take yet with `StepNotReadyException`; one whose state key or command
failed with `StepCommandFailedException` (none of these three ran); one whose
output does not fit in a message with `StepResultTooLargeException`; one whose
session ended before its result came with `StepSessionEndedException` (whether it
ran is unknown); a request too large to send with `MessageTooLargeException`
(nothing was sent). A stepped `connect()` fails with
`DataChannelChunkingRequiredException` when the data channel did not negotiate
chunking, which a stepped session needs.
`stepTimeoutSeconds(...)` bounds a step (default 300 s). A message's limit is the
smaller of `maxMessageSize(...)` (default 256 MiB) and the runtime's, which is 64 MiB
unless the model raises it in its `reactor.yaml` (`runtime.webrtc.max_message_size`). See
[`Example09SteppedGeneration`](examples/src/main/java/inc/reactor/examples/Example09SteppedGeneration.java).

## Streams

> **Experimental.** Streams may change in a minor release.

A stream sends an input track a run of frames with a start and an end, on the
data channel, as fast as you have them: one reply of speech, say, that a
talking-avatar model starts rendering before the whole reply has arrived. The
model reads every frame tagged with the stream's id, then an end frame.

```java
try (TrackStream reply = reactor.track("agent_audio").openStream()) {
    for (short[] chunk : speech) {              // int16 PCM, as it is generated
        reply.write(chunk, 24_000, 1);
    }
    reply.end();
}                                               // close() releases it
```

```kotlin
client.track("agent_audio").openStream().use { reply ->
    speech.forEach { chunk -> reply.write(chunk, 24_000, 1) }
    reply.end()
}
```

`write` takes what the track's kind takes, as `pushFrame` does: interleaved
int16 PCM from 8 to 192 kHz with 1 to 8 channels, or a BGRA or RGB picture. The
first write fixes an audio stream's rate and channels. A stream needs no
`publish()`, works in streamed and stepped sessions, and up to four can be open
on a track at once. It needs reactor-runtime 3.13.0 or later; on an older
runtime `openStream()` throws `InvalidStateException`. When the runtime refuses
a stream, `onError` reports `StreamRefusedException` and every later `write` and
`end` throws it. A stream ends with its connection: after a reconnect, open a
new one. `close()` ends a stream that sent frames, best effort, and never
throws; call `end()` first to learn whether the end went out. See
[`Example10Stream`](examples/src/main/java/inc/reactor/examples/Example10Stream.java).

## From Kotlin

`reactor-sdk-kotlin` is a facade over the same binding, not a second one. It holds
no native symbol — `scripts/check-abi-parity.py` fails the build if one appears
there — and every method forwards to the Java client underneath, which is what
keeps the two from being able to disagree.

```kotlin
implementation("inc.reactor:reactor-sdk-kotlin:1.0.0")
```

```kotlin
ReactorClient.open(reactorOptions(apiUrl, "reactor/helios") { apiKey(apiKey) }).use { client ->
    client.connect()

    client.sendCommand("set_prompt", JsonValue.`object`().put("prompt", prompt).build())
    client.sendCommand("start")

    client.track("main_video").onVideoFrame { frame ->
        render(frame.toByteArray(), frame.width(), frame.height())
    }

    client.statusFlow().collect { println(it) }
}
```

What it adds: `suspend` in place of every `CompletableFuture`, a `Flow` for each
control event, `Dispatchers.Main.asReactorDispatcher()` for a UI toolkit's thread,
tracks as a plain `List<ReactorTrack>` with `tracks["main_video"]`, and a builder
block for the options.

Two things it does **not** do. Frames stay a callback: they arrive on the FFI's
delivery thread and blocking there is the backpressure — while a handler runs, the
FFI keeps only the newest frame. A flow puts a channel in between, which turns a
bounded frame drop into unbounded latency and memory. `videoFrames()` and
`audioFrames()` exist for callers who want one anyway, conflated so they drop in
the same shape the FFI already does, and their KDoc says so. And nullability needs
no wrapper: the Java modules are `@NullMarked`, so Kotlin already sees which types
can be null.

Cancelling a coroutine that awaits one of these cancels **the await, not the
operation** — the native call is already in flight and cannot be recalled. A
command whose caller walked away still reached the model.

### Versioning

`reactor-sdk` and `reactor-sdk-kotlin` carry **one version between them**. Both
are published from this build, from the single `version=` line in
`gradle.properties`, so a release of either is a release of both. Pin whichever
you depend on and there is nothing to work out: there is no pairing table, and no
release in which the facade lags the binding it forwards to.

The facade is a separate coordinate rather than part of `reactor-sdk` for one
reason — it carries `kotlinx-coroutines-core`, and a Java consumer should not.
That is a packaging decision, not a lifecycle one.

## Finding the native library

`libreactor_ffi` is looked for in three places, in this order. The order is part
of the SDK's contract, not an implementation detail:

1. **`REACTOR_FFI_LIB`**, pointing straight at a library file. It always wins,
   and pointing it at something that is not a file is an error rather than a
   fallthrough — someone who set it meant to use *that* library.
2. **The packaged resource** for this platform, extracted to a versioned cache
   directory. This is how a normal consumer gets one, with nothing configured.
3. **An enclosing checkout's `target/release`**, which is what makes running the
   published SDK against a local `cargo build -p reactor-ffi --release` work.

Failing to find one reports all three attempts, because the step you are failing
at is the only useful thing to know.

**Rebuild the library after pulling changes under `crates/`.** The exported
surface is hand-copied in several places and checked by name, so a library older
than the crates still links and still resolves every symbol — it only misbehaves
at the call, which looks like a hang rather than a version error. This SDK checks
`reactor_abi_version()` at load and refuses a mismatch, which turns most of that
into a message; it cannot catch a function whose *signature* changed under a name
that stayed the same. `scripts/check-abi-parity.py` covers that half, and for
this binding it also compares the arity each `FunctionDescriptor` declares
against the header's own prototype — a check the other bindings' declarations
cannot be taken apart for.

## Development

The whole toolchain — the JDK and Gradle included — is pinned by
[mise](https://mise.jdx.dev) and locked in `mise.lock` at the repository root.
There is **no Gradle wrapper**: it would be a second, unlocked source of truth
for the Gradle version, and mise's `[tools]` table is deliberately the only one.

```bash
mise install                 # the pinned JDK, Gradle and everything else
mise run build:java          # jars
mise run test:java           # unit tests
mise run lint:java           # formatting (palantir-java-format, via Spotless)
mise run fmt:java            # apply formatting
```

Compilation always targets release 22, whichever JDK runs the build. To build
on the floor rather than on the pinned JDK — what CI's second matrix leg does —
make that JDK the one Gradle runs on:

```bash
mise exec java@temurin-22.0.2+9 -- \
  gradle --project-dir sdks/java -PreactorJdk=22 test
```

## Layout

| Module | What it is |
| --- | --- |
| `reactor-sdk` | the binding and the public API |
| `reactor-sdk-natives` | every platform's library in the main jar, plus one classified artifact each |
| `reactor-sdk-audio` | optional microphone and speaker helpers; nothing that opens audio hardware is on the mandatory import path |
| `reactor-sdk-jackson` | optional interop between `JsonValue` and Jackson's `JsonNode` |
| `reactor-sdk-kotlin` | optional Kotlin facade over the binding; holds no native symbol of its own |
| `examples` | the numbered scenarios every Reactor SDK ships |
| `integration-tests` | the live suite, against a real model |
| `endurance-tests` | long-running leak and resource-trend scenarios |

`integration-tests` and `endurance-tests` are excluded from `check`: both need a
live session, so neither can gate a unit-test run.

[ffm]: https://docs.oracle.com/en/java/javase/22/core/foreign-function-and-memory-api.html
[REA-6435]: https://linear.app/reactor-team/issue/REA-6435
