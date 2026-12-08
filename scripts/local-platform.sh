#!/usr/bin/env bash
# Start or stop the local platform the SDK integration suites run against:
# integration-tests/platform/local_platform.py in front of a pool of
# reactor-runtime processes serving integration-tests/echo.
#
#   scripts/local-platform.sh start   # background; returns once it serves
#   scripts/local-platform.sh stop
#
# Then point a suite at it:
#   REACTOR_API_URL=http://localhost:18080 INTEGRATION_TESTS_REACTOR_API_KEY=local
#
# Environment (all optional): PLATFORM_PORT (18080), PLATFORM_RUNTIMES (4),
# PLATFORM_FIRST_RUNTIME_PORT (18100), PLATFORM_DIR (where the venv, pid file
# and logs go; default integration-tests/.platform).
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
STATE="${PLATFORM_DIR:-$ROOT/integration-tests/.platform}"
VENV="$STATE/venv"
PID="$STATE/platform.pid"
PORT="${PLATFORM_PORT:-18080}"
LOGS="$STATE/logs"

start() {
  if [[ -f "$PID" ]] && kill -0 "$(cat "$PID")" 2>/dev/null; then
    echo "local platform already running (pid $(cat "$PID"))"
    return 0
  fi
  mkdir -p "$STATE" "$LOGS"
  if [[ ! -x "$VENV/bin/python" ]]; then
    uv venv --quiet --python 3.12 "$VENV"
  fi
  VIRTUAL_ENV="$VENV" uv pip install --quiet \
    -r "$ROOT/integration-tests/echo/requirements.txt" \
    -r "$ROOT/integration-tests/platform/requirements.txt"

  PLATFORM_LOG_DIR="$LOGS" PLATFORM_PORT="$PORT" \
    nohup "$VENV/bin/python" "$ROOT/integration-tests/platform/local_platform.py" \
    >"$LOGS/platform.log" 2>&1 &
  echo $! >"$PID"

  for _ in $(seq 1 240); do
    if curl -sf -X POST "http://127.0.0.1:$PORT/tokens" >/dev/null 2>&1; then
      echo "local platform serving on http://localhost:$PORT (pid $(cat "$PID"))"
      return 0
    fi
    if ! kill -0 "$(cat "$PID")" 2>/dev/null; then
      echo "local platform exited during startup:" >&2
      tail -n 50 "$LOGS"/*.log >&2 || true
      return 1
    fi
    sleep 0.5
  done
  echo "local platform did not start within 120 s:" >&2
  tail -n 50 "$LOGS"/*.log >&2 || true
  return 1
}

stop() {
  if [[ -f "$PID" ]]; then
    local pid
    pid="$(cat "$PID")"
    if kill -0 "$pid" 2>/dev/null; then
      kill -TERM "$pid"
      for _ in $(seq 1 40); do
        kill -0 "$pid" 2>/dev/null || break
        sleep 0.5
      done
      kill -KILL "$pid" 2>/dev/null || true
    fi
    rm -f "$PID"
  fi
  echo "local platform stopped"
}

case "${1:-}" in
  start) start ;;
  stop) stop ;;
  *)
    echo "usage: $0 start|stop" >&2
    exit 2
    ;;
esac
