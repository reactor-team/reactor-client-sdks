# Local platform for the SDK integration suites

Every SDK's integration suite (`sdks/*/integration-tests`, and Swift's
`IntegrationTests`) runs in CI against a platform that lives in this folder,
started by the job itself. No run shares capacity, quota or a session with any
other run, so a stack of PRs pushed at once cannot exhaust anything, and no
secret is needed, so fork PRs run the suites too.

Production is still exercised before anything ships: each `release-*.yml`
runs the same suites against `api.reactor.inc` before it publishes.

## What is here

- `echo/` — the model the suites run against, a `ReactorApp` served by
  `reactor-runtime`. It loops the client's webcam and microphone back and
  carries the surface the suites assert on: the commands `set_effect`,
  `set_intensity`, `set_overlay_image` and `get_status`, the
  `effect_changed` and `status` messages, the tracks `webcam`, `mic`,
  `main_video` and `main_audio`, recording, and stepped sessions. A suite
  that needs more of a model adds it here.
- `platform/local_platform.py` — a stand-in for the coordinator. It starts a
  pool of runtimes, each serving `echo/`, and answers the calls an SDK makes
  in its normal, non-local mode: `POST /tokens` (any key is accepted),
  `POST /sessions`, `GET` and `DELETE /sessions/{id}`. Each session gets a
  runtime of its own; when every runtime is busy, a create waits for one to
  free up. Signaling, uploads and clip downloads are forwarded to the runtime
  holding the session.

Because the SDKs connect exactly as they do against production, the suites
also cover the create, poll and delete calls, not only the runtime.

## Running a suite against it

```sh
mise run integration:platform:start     # needs uv; returns once it serves
REACTOR_API_URL=http://localhost:18080 INTEGRATION_TESTS_REACTOR_API_KEY=local \
  mise run test:python:integration-tests
mise run integration:platform:stop
```

Any suite works the same way. The Android emulator reaches the host as
`http://10.0.2.2:18080`.

`scripts/local-platform.sh` keeps a venv, the pid file and the logs
(`platform.log` and one `runtime-<port>.log` per runtime) in
`integration-tests/.platform/`. CI uploads the logs when a suite fails.

| Variable | Default | |
|---|---|---|
| `PLATFORM_PORT` | `18080` | Where the platform listens. |
| `PLATFORM_RUNTIMES` | `4` | How many runtimes it starts. |
| `PLATFORM_FIRST_RUNTIME_PORT` | `18100` | The runtimes take consecutive ports from here. |
| `PLATFORM_PLACEMENT_TIMEOUT_SECONDS` | `300` | How long a create waits for a free runtime before answering 503. |

## Updating the runtime

The runtime version is pinned twice and both move together:
`echo/requirements.txt` (what the platform installs) and
`echo/reactor.yaml`'s `build.runtime_version`.
