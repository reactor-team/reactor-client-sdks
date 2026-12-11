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
# With ROBOT_RUNTIMES, also one runtime per variant of
# integration-tests/robot-echo, the robot policy the robot SDK's suite runs
# against, in a venv of its own. The Python suite's CI job starts these four:
#   ROBOT_RUNTIMES="streamed:18082 cameras:18083 episodes:18084 history:18085"
#   streamed  http://localhost:18082  REACTOR_ROBOT_API_URL
#   cameras   http://localhost:18083  REACTOR_ROBOT_CAMERAS_API_URL
#   episodes  http://localhost:18084  REACTOR_ROBOT_EPISODES_API_URL
#   history   http://localhost:18085  REACTOR_ROBOT_HISTORY_API_URL
#
# Environment (all optional): LOCAL_RUNTIMES (2), LOCAL_RUNTIME_PORT (18080,
# the first port; the rest follow), ROBOT_RUNTIMES (the robot runtimes as
# variant:port, space separated; none by default), LOCAL_RUNTIME_DIR (venvs,
# pid files and logs; default integration-tests/.runtime).
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
STATE="${LOCAL_RUNTIME_DIR:-$ROOT/integration-tests/.runtime}"
VENV="$STATE/venv"
ROBOT_VENV="$STATE/venv-robot"
LOGS="$STATE/logs"
COUNT="${LOCAL_RUNTIMES:-2}"
FIRST_PORT="${LOCAL_RUNTIME_PORT:-18080}"
ROBOT_RUNTIMES="${ROBOT_RUNTIMES:-}"

ports() {
  seq "$FIRST_PORT" $((FIRST_PORT + COUNT - 1))
}

robot_ports() {
  for runtime in $ROBOT_RUNTIMES; do
    echo "${runtime#*:}"
  done
}

# Starts one runtime on $1, serving the model in $2 with the python in $3;
# the rest of the arguments are extra environment for it.
serve() {
  local port="$1" model="$2" python="$3"
  shift 3
  if [[ -f "$STATE/$port.pid" ]] && kill -0 "$(cat "$STATE/$port.pid")" 2>/dev/null; then
    return
  fi
  # STUN_SERVERS=none: the client is on this machine (or an emulator on
  # it), so host candidates are enough. ORPHAN_TIMEOUT_SECONDS: a runtime
  # holds one session, and a client that goes away without stopping it
  # (close(), a failed test) would otherwise block the next test for the
  # default 60 s; the suites retry a connect that finds it still busy.
  (
    cd "$model"
    env "$@" PORT="$port" STUN_SERVERS=none ORPHAN_TIMEOUT_SECONDS="${ORPHAN_TIMEOUT_SECONDS:-3}" \
      REACTOR_RECORDINGS_DIR="$STATE/recordings-$port" \
      nohup "$python" -m reactor_runtime.serve >"$LOGS/runtime-$port.log" 2>&1 &
    echo $! >"$STATE/$port.pid"
  )
}

state_of() {
  curl -sf "http://127.0.0.1:$1/health" 2>/dev/null | sed -n 's/.*"state":"\([a-z]*\)".*/\1/p'
}

# Installs reactor-runtime into the robot venv, built from source at the
# commit integration-tests/robot-echo/runtime-commit names: the robot app is in
# no release yet. The build needs the generated wire bindings, which the
# runtime's own scripts/fetch-wire.py vendors from their pinned release.
install_robot_runtime() {
  local commit src
  commit="$(tr -d '[:space:]' <"$ROOT/integration-tests/robot-echo/runtime-commit")"
  src="$STATE/reactor-runtime-$commit"
  if [[ ! -d "$src" ]]; then
    rm -rf "$src.partial"
    git clone --quiet --filter=blob:none https://github.com/reactor-team/reactor-runtime "$src.partial"
    git -C "$src.partial" checkout --quiet "$commit"
    "$ROBOT_VENV/bin/python" "$src.partial/scripts/fetch-wire.py"
    mv "$src.partial" "$src"
  fi
  VIRTUAL_ENV="$ROBOT_VENV" uv pip install --quiet "$src" \
    -r "$ROOT/integration-tests/robot-echo/requirements.txt"
}

start() {
  mkdir -p "$STATE" "$LOGS"
  if [[ ! -x "$VENV/bin/python" ]]; then
    uv venv --quiet --python 3.12 "$VENV"
  fi
  VIRTUAL_ENV="$VENV" uv pip install --quiet -r "$ROOT/integration-tests/echo/requirements.txt"

  for port in $(ports); do
    serve "$port" "$ROOT/integration-tests/echo" "$VENV/bin/python"
  done

  if [[ -n "$ROBOT_RUNTIMES" ]]; then
    if [[ ! -x "$ROBOT_VENV/bin/python" ]]; then
      uv venv --quiet --python 3.12 "$ROBOT_VENV"
    fi
    install_robot_runtime
    for runtime in $ROBOT_RUNTIMES; do
      serve "${runtime#*:}" "$ROOT/integration-tests/robot-echo" "$ROBOT_VENV/bin/python" \
        ROBOT_ECHO_VARIANT="${runtime%%:*}"
    done
  fi

  for port in $(ports) $(robot_ports); do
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
