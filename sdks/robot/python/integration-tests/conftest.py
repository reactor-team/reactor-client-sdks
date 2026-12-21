"""Shared configuration and helpers for the Robot SDK integration suite.

Real `reactor_robot` clients — real `libreactor_robot`, real WebRTC — against
the reference robot policy, `integration-tests/robot-echo`, served by local
runtimes (one per variant) or by a platform. Nothing here is mocked. See
README.md.

Lives outside `tests/`'s `testpaths`, so it never runs as part of `mise run
test:robot-python`'s faked-library unit suite: only `mise run
test:robot-python:integration-tests` (`pytest integration-tests/tests`) picks
it up.

The same environment variables as `sdks/python/integration-tests`, which this
suite was part of before the Robot SDK had a package of its own.
"""

from __future__ import annotations

import asyncio
import json
import os
import sys
import time
import urllib.request
from collections.abc import Callable
from pathlib import Path

# pyproject.toml's `--import-mode=importlib` does not add each conftest.py's
# directory to sys.path, and every test here wants plain `from conftest import
# ...`, so it is added back once.
sys.path.insert(0, str(Path(__file__).parent))

import pytest

from reactor_robot import DEFAULT_API_URL

# ── configuration ────────────────────────────────────────────────────────────

API_URL = os.environ.get("REACTOR_API_URL", DEFAULT_API_URL)
LOCAL = os.environ.get("REACTOR_LOCAL", "").lower() in ("1", "true")
API_KEY = os.environ.get("INTEGRATION_TESTS_REACTOR_API_KEY")
# Whether the robot tests run against local runtimes serving
# integration-tests/robot-echo: always in local mode, and, with
# REACTOR_ROBOT_LOCAL=true, also when a key is set for a platform, as the
# release workflow does: no platform model serves the robot policy to the CI
# key.
ROBOT_LOCAL = LOCAL or os.environ.get("REACTOR_ROBOT_LOCAL", "").lower() in ("1", "true")
# The reference robot policy, one runtime per variant when ROBOT_LOCAL
# (integration-tests/robot-echo, started by scripts/local-runtime.sh with
# ROBOT_RUNTIMES); against a platform, the same API URL as REACTOR_API_URL.
ROBOT_API_URL = os.environ.get("REACTOR_ROBOT_API_URL", API_URL)
# The variant with three cameras and a deadline for a late one.
ROBOT_CAMERAS_API_URL = os.environ.get("REACTOR_ROBOT_CAMERAS_API_URL", API_URL)
# The variant whose policy runs only inside an episode a client starts.
ROBOT_EPISODES_API_URL = os.environ.get("REACTOR_ROBOT_EPISODES_API_URL", API_URL)
# The variant whose observation holds a window of several instants.
ROBOT_HISTORY_API_URL = os.environ.get("REACTOR_ROBOT_HISTORY_API_URL", API_URL)
# The variant whose policy waits for the robot's report of each chunk.
ROBOT_EXECUTED_API_URL = os.environ.get("REACTOR_ROBOT_EXECUTED_API_URL", API_URL)

if not ROBOT_LOCAL and not API_KEY:
    pytest.exit(
        "INTEGRATION_TESTS_REACTOR_API_KEY is required unless REACTOR_LOCAL=true or "
        "REACTOR_ROBOT_LOCAL=true — see sdks/robot/python/integration-tests/README.md.",
        returncode=1,
    )


# ── session-creation pacing ──────────────────────────────────────────────────
#
# A platform's session-creation quota is per API key across the whole suite,
# so every session creation goes through one process-wide gate, as in
# sdks/python/integration-tests/conftest.py.
_SESSION_CREATE_INTERVAL = 0.7  # seconds; ~86/min, under the 100/min quota
_session_create_lock = asyncio.Lock()
_last_session_create_at = 0.0

# How long a local connect waits for the runtime to free up: well past the
# orphan timeout scripts/local-runtime.sh starts it with.
_LOCAL_BUSY_TIMEOUT = 30.0


async def pace_session_create(api_url: str | None = None) -> None:
    """Wait for this process's turn to create a session, against every other
    session creation paced here: a `Robot`'s own `connect` creates one.

    Given the `api_url` of a local runtime the session is for (a robot test
    with ROBOT_LOCAL), also wait until that runtime is free: it serves one
    session, and refuses another while the one before is still closing.
    """
    global _last_session_create_at
    async with _session_create_lock:
        now = asyncio.get_running_loop().time()
        wait = _last_session_create_at + _SESSION_CREATE_INTERVAL - now
        if wait > 0:
            await asyncio.sleep(wait)
        _last_session_create_at = asyncio.get_running_loop().time()
    if ROBOT_LOCAL and api_url is not None:
        await _wait_until_free(api_url)


async def _wait_until_free(api_url: str) -> None:
    """Wait until the local runtime at `api_url` reports itself available,
    as scripts/local-runtime.sh does before a suite starts."""

    def state() -> str | None:
        try:
            with urllib.request.urlopen(f"{api_url}/health", timeout=2) as response:
                return json.load(response).get("state")
        except (OSError, ValueError):
            return None

    deadline = asyncio.get_running_loop().time() + _LOCAL_BUSY_TIMEOUT
    while await asyncio.to_thread(state) != "available":
        if asyncio.get_running_loop().time() > deadline:
            raise TimeoutError(f"the local runtime at {api_url} stayed busy")
        await asyncio.sleep(0.25)


async def wait_until(
    predicate: Callable[[], bool], *, timeout: float = 10.0, interval: float = 0.1
) -> None:
    """Poll `predicate` until it's true or `timeout` elapses.

    For anything fed from a callback that runs off the event loop, where
    asyncio's own primitives are unsafe to touch: a list or counter the
    callback appends to is polled here instead.
    """
    deadline = time.monotonic() + timeout
    while not predicate():
        if time.monotonic() >= deadline:
            raise TimeoutError(f"condition not met within {timeout}s")
        await asyncio.sleep(interval)
