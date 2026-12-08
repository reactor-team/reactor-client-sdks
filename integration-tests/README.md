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
on: the commands `set_effect`, `set_intensity`, `set_overlay_image` and
`get_status`, the `effect_changed` and `status` messages, the tracks `webcam`,
`mic`, `main_video` and `main_audio`, recording, and stepped sessions. A suite
that needs more of a model adds it here.

## Running a suite locally

```sh
mise run integration:runtime:start      # needs uv; returns once both are ready
REACTOR_LOCAL=true \
REACTOR_API_URL=http://localhost:18080 \
REACTOR_SECOND_API_URL=http://localhost:18081 \
  mise run test:python:integration-tests
mise run integration:runtime:stop
```

Any suite works the same way. The Android emulator reaches the host as
`10.0.2.2`, so it takes `http://10.0.2.2:18080` and `http://10.0.2.2:18081`.

`scripts/local-runtime.sh` keeps a venv, the pid files and one
`runtime-<port>.log` per runtime in `integration-tests/.runtime/`. CI uploads
the logs when a suite fails.

| Variable | Default | |
|---|---|---|
| `LOCAL_RUNTIMES` | `2` | How many runtimes to start. |
| `LOCAL_RUNTIME_PORT` | `18080` | The first one's port; the rest follow. |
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
