#!/usr/bin/env bash
# Start or stop the local reactor-runtime processes the SDK integration suites
# connect to directly (the SDKs' local mode), each serving integration-tests/echo.
#
#   scripts/local-runtime.sh start   # background; returns once every runtime is ready
#   scripts/local-runtime.sh stop
#
# Then point a suite at the first one:
#   REACTOR_LOCAL=true REACTOR_API_URL=http://localhost:18080
# The second one (http://localhost:18081) is for the few tests that hold two
# sessions at once: REACTOR_SECOND_API_URL.
#
# Environment (all optional): LOCAL_RUNTIMES (2), LOCAL_RUNTIME_PORT (18080,
# the first port; the rest follow), LOCAL_RUNTIME_DIR (venv, pid files and
# logs; default integration-tests/.runtime).
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
STATE="${LOCAL_RUNTIME_DIR:-$ROOT/integration-tests/.runtime}"
VENV="$STATE/venv"
LOGS="$STATE/logs"
COUNT="${LOCAL_RUNTIMES:-2}"
FIRST_PORT="${LOCAL_RUNTIME_PORT:-18080}"

ports() {
  seq "$FIRST_PORT" $((FIRST_PORT + COUNT - 1))
}

state_of() {
  curl -sf "http://127.0.0.1:$1/health" 2>/dev/null | sed -n 's/.*"state":"\([a-z]*\)".*/\1/p'
}

start() {
  mkdir -p "$STATE" "$LOGS"
  if [[ ! -x "$VENV/bin/python" ]]; then
    uv venv --quiet --python 3.12 "$VENV"
  fi
  VIRTUAL_ENV="$VENV" uv pip install --quiet -r "$ROOT/integration-tests/echo/requirements.txt"

  for port in $(ports); do
    if [[ -f "$STATE/$port.pid" ]] && kill -0 "$(cat "$STATE/$port.pid")" 2>/dev/null; then
      continue
    fi
    # STUN_SERVERS=none: the client is on this machine (or an emulator on
    # it), so host candidates are enough. ORPHAN_TIMEOUT_SECONDS: a runtime
    # holds one session, and a client that goes away without stopping it
    # (close(), a failed test) would otherwise block the next test for the
    # default 60 s; the suites retry a connect that finds it still busy.
    (
      cd "$ROOT/integration-tests/echo"
      PORT="$port" STUN_SERVERS=none ORPHAN_TIMEOUT_SECONDS="${ORPHAN_TIMEOUT_SECONDS:-3}" \
        REACTOR_RECORDINGS_DIR="$STATE/recordings-$port" \
        nohup "$VENV/bin/python" -m reactor_runtime.serve >"$LOGS/runtime-$port.log" 2>&1 &
      echo $! >"$STATE/$port.pid"
    )
  done

  for port in $(ports); do
    local ready=""
    for _ in $(seq 1 240); do
      if [[ "$(state_of "$port")" == "available" ]]; then
        ready=1
        break
      fi
      if ! kill -0 "$(cat "$STATE/$port.pid")" 2>/dev/null; then
        break
      fi
      sleep 0.5
    done
    if [[ -z "$ready" ]]; then
      echo "local runtime on :$port did not become ready:" >&2
      tail -n 50 "$LOGS/runtime-$port.log" >&2 || true
      return 1
    fi
    echo "local runtime ready on http://localhost:$port"
  done
}

stop() {
  for pidfile in "$STATE"/*.pid; do
    [[ -e "$pidfile" ]] || continue
    local pid
    pid="$(cat "$pidfile")"
    if kill -0 "$pid" 2>/dev/null; then
      kill -TERM "$pid"
      for _ in $(seq 1 40); do
        kill -0 "$pid" 2>/dev/null || break
        sleep 0.5
      done
      kill -KILL "$pid" 2>/dev/null || true
    fi
    rm -f "$pidfile"
  done
  echo "local runtimes stopped"
}

case "${1:-}" in
  start) start ;;
  stop) stop ;;
  *)
    echo "usage: $0 start|stop" >&2
    exit 2
    ;;
esac
