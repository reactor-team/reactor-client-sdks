"""A recorded robot is replayed to the model with faults injected, and every
fault shows in the model's `robot_status`.

`reactor-robot replay` end to end — the command-line tool built with
`libreactor_ffi`, real WebRTC — against the reference robot policy,
`reactor/robot-echo` by default (override with `REACTOR_ROBOT_MODEL_NAME`), in
a streamed session. The model must take three cameras, `scene`, `wrist_left`
and `wrist_right`, plus a state; give a late camera a deadline well under
`DELAY_MS`; and, past it, repeat the camera's last frame
(`on_late="repeat_last"`).

The test writes a recording of `CAPTURES` captures at `HZ`, every camera and
the state under one stamp per capture, and replays it once, at its own rate
and stamps, with one fault after another, each on its own span of captures:

- `wrist_left` delayed by `DELAY_MS`, then every `wrist_right` frame dropped:
  the model's synchronizer counts sets taken with a camera repeated or
  missing, or dropped for one, as `late` and `late_dropped`, which go up;
- the link cut for `CUT_MS`: the frames due meanwhile are lost, the states
  arrive when it is back. The model takes nothing in while it is down, its
  `observe.accepted` and `sync.pushed` standing still across the statuses it
  sends meanwhile, and takes every held state once it is back;
- every stamp from `BACK_AT` on moved `BACK_MS` back, behind the stamps the
  model already took: it drops each of those items as stale, however far
  back, and its `sync.stale` goes up by one for every state at least, since
  the reliable data channel delivers every one.

The tool prints each `robot_status` with the newest capture sent by then, so
the test compares the counts before a fault with those after it, and does not
depend on what the session's first seconds do to them. The cut is long enough
for the model's statuses, one a second, to land inside it at least three
times.

The binary comes from `REACTOR_ROBOT_CLI`, or from `target/release` or
`target/debug` at the repository root; `cargo build -p reactor-robot-ffi --release`
builds it.
"""

from __future__ import annotations

import asyncio
import json
import os
import subprocess
from pathlib import Path
from typing import Any

import pytest
from conftest import API_KEY, ROBOT_CAMERAS_API_URL, ROBOT_LOCAL, pace_session_create

from reactor_sdk._auth import fetch_jwt

MODEL_NAME = os.environ.get("REACTOR_ROBOT_MODEL_NAME", "reactor/robot-echo")
CAMERAS = ("scene", "wrist_left", "wrist_right")
WIDTH, HEIGHT = 64, 48
HZ = 30
PERIOD_US = 1_000_000 // HZ
CAPTURES = 420

# One fault after another, each on its own captures, with clean captures
# before the first, while the session settles, and between them.
CLEAN_UNTIL = 90
DELAY_MS = 400
DELAY_SPAN = (90, 120)
DROP_SPAN = (150, 180)
CUT_AT, CUT_MS = 195, 3_500
# The first capture due once the link is back.
CUT_END = CUT_AT + -(-CUT_MS * 1000 // PERIOD_US)
BACK_AT, BACK_MS = 360, -20_000

TIMEOUT_S = 120.0
REPO_ROOT = Path(__file__).resolve().parents[4]


def _cli() -> Path:
    """The `reactor-robot` binary to run."""
    explicit = os.environ.get("REACTOR_ROBOT_CLI")
    if explicit:
        return Path(explicit)
    for profile in ("release", "debug"):
        path = REPO_ROOT / "target" / profile / "reactor-robot"
        if path.is_file():
            return path
    pytest.fail(
        "no reactor-robot binary: run `cargo build -p reactor-robot-ffi --release` "
        "or set REACTOR_ROBOT_CLI"
    )


def _record(directory: Path) -> None:
    """A recording of `CAPTURES` captures at `HZ`, one frame per camera and a
    state each, all under the capture's stamp."""
    lines = []
    for i in range(CAPTURES):
        frames = {}
        for c, camera in enumerate(CAMERAS):
            file = Path(camera) / f"{i:05d}.rgb"
            (directory / camera).mkdir(exist_ok=True)
            pixel = bytes(((i + 40 * c) % 256, (i * 7) % 256, (i * 13 + c) % 256))
            (directory / file).write_bytes(pixel * (WIDTH * HEIGHT))
            frames[camera] = {"file": str(file), "width": WIDTH, "height": HEIGHT}
        lines.append(
            json.dumps(
                {
                    "capture_time_us": 1_000_000 + i * PERIOD_US,
                    "state": {"seq": i},
                    "frames": frames,
                }
            )
        )
    (directory / "captures.jsonl").write_text("\n".join(lines) + "\n")


def _late(status: dict[str, Any]) -> int:
    """Sets the model took with a late camera, and captures it dropped for one."""
    sync = status["sync"]
    return int(sync.get("late", 0)) + int(sync.get("late_dropped", 0))


def _stale(status: dict[str, Any]) -> int:
    return int(status["sync"].get("stale", 0))


def _last_before(statuses: list[dict[str, Any]], capture: int) -> dict[str, Any] | None:
    """The newest status received before capture `capture` was sent."""
    before = [
        s["status"]
        for s in statuses
        if s["sent_capture"] is not None and s["sent_capture"] < capture
    ]
    return before[-1] if before else None


async def test_injected_faults_show_as_late_and_stale_in_robot_status(tmp_path: Path) -> None:
    cli = _cli()
    _record(tmp_path)
    env = dict(os.environ)
    if not ROBOT_LOCAL:
        assert API_KEY is not None
        env["REACTOR_JWT"] = await asyncio.to_thread(fetch_jwt, API_KEY, ROBOT_CAMERAS_API_URL)
    args = [
        str(cli),
        "replay",
        str(tmp_path),
        "--model",
        MODEL_NAME,
        "--api-url",
        ROBOT_CAMERAS_API_URL,
        "--delay",
        f"wrist_left={DELAY_MS}@{DELAY_SPAN[0]}..{DELAY_SPAN[1]}",
        "--drop",
        f"wrist_right=1@{DROP_SPAN[0]}..{DROP_SPAN[1]}",
        "--cut",
        f"{CUT_AT}:{CUT_MS}",
        "--shift",
        f"*={BACK_MS}@{BACK_AT}",
    ]
    if ROBOT_LOCAL:
        args.append("--local")

    await pace_session_create(ROBOT_CAMERAS_API_URL)
    run = await asyncio.to_thread(
        subprocess.run, args, env=env, capture_output=True, text=True, timeout=TIMEOUT_S
    )
    assert run.returncode == 0, f"reactor-robot exited {run.returncode}:\n{run.stderr[-4000:]}"
    events = [json.loads(line) for line in run.stdout.splitlines() if line.strip()]
    kinds = [e["event"] for e in events]
    assert kinds[0] == "connected" and kinds[-1] == "done", kinds
    assert events[0]["cameras"] == list(CAMERAS)
    statuses = [e for e in events if e["event"] == "status"]
    done = events[-1]
    final = done["status"]
    assert final is not None, "no robot_status after the replay"

    # The faults went in as asked: what the tool injected.
    report = done["report"]
    injected = report["injected"]
    span = DELAY_SPAN[1] - DELAY_SPAN[0]
    assert report["captures"] == CAPTURES
    assert injected["delayed"] == span
    assert injected["dropped"] == DROP_SPAN[1] - DROP_SPAN[0]
    assert injected["held"] > 0 and injected["lost"] == len(CAMERAS) * injected["held"]
    assert injected["shifted"] == (CAPTURES - BACK_AT) * (len(CAMERAS) + 1)
    assert report["send_errors"] == 0
    assert final["steps"] > 0 and done["actions"] > 0, "the policy never ran"

    # The late camera and the dropped one: sets late, or dropped for it.
    before_faults = _last_before(statuses, CLEAN_UNTIL)
    late_before = _late(before_faults) if before_faults is not None else 0
    after_late = _last_before(statuses, BACK_AT)
    assert after_late is not None, "no robot_status between the faults and the stamps going back"
    assert _late(after_late) > late_before, (
        f"late went from {late_before} to {_late(after_late)} across the delay and the drop"
    )

    # The cut, as the model saw it: while the link was down, with nothing
    # sent after capture CUT_AT - 1, no state and no frame reached it. The
    # first status of the cut may have been written before the last ones sent
    # ahead of it arrived; the ones after it come a second later or more.
    during = [s["status"] for s in statuses if s["sent_capture"] == CUT_AT - 1]
    assert len(during) >= 3, f"{len(during)} robot_status inside the {CUT_MS} ms cut"
    for counts in (lambda s: s["observe"]["accepted"], lambda s: int(s["sync"]["pushed"])):
        seen = [counts(s) for s in during[1:]]
        assert len(set(seen)) == 1, f"the model took input in while the link was down: {seen}"
    # Once it was back, the model took every held state in: more than the
    # captures sent after the cut and before the stamps went back could account for.
    assert BACK_AT - CUT_END < injected["held"]
    took = after_late["observe"]["accepted"] - during[-1]["observe"]["accepted"]
    assert took >= injected["held"], (
        f"the model took {took} states after the cut, {injected['held']} were held"
    )

    # The stamps going back: every state from then on is stale, however far back.
    went_back = _stale(final) - _stale(after_late)
    assert went_back >= CAPTURES - BACK_AT, (
        f"{went_back} items dropped as stale after the stamps went back, "
        f"{CAPTURES - BACK_AT} states at least were sent: {final['sync']}"
    )
