"""A robot runs an episode, reads back what each of its steps did, records
it, and exports it as a LeRobot dataset and as an MCAP file.

`reactor_robot.Robot` and the `reactor-robot export` command-line tool end
to end — real `libreactor_robot`, real WebRTC — against a variant of the
reference robot policy with explicit episodes, `reactor/robot-echo-episodes`
by default (override with `REACTOR_ROBOT_EPISODES_MODEL_NAME`), in a streamed
session. The model must save step results, and with them its observations
(`save_observations`): each step keeps `step.json`, `episode.json`,
`inputs.mp4` with the `scene` camera's frame, and `state.json`.

The robot streams captures of `scene` plus a state, starts an episode, waits
for `WANTED_ACTIONS` chunks of it, and ends it as a success. Then:

- `ep.steps()` lists the episode's steps, in order, each naming the episode,
  its task, the stamp of a capture the robot sent, and the files it kept;
- `ep.record()` copies them to a directory, with the episode as it ended;
- `reactor-robot export` turns that directory into a LeRobot dataset, one
  row and one video frame per step, and into an MCAP file, one message per
  step on each topic. Both are checked by their structure: the Parquet and
  MP4 files their magic and sample counts, the MCAP file its magic. The MP4
  file is also decoded with PyAV, an FFmpeg decoder independent of the SDK,
  frame by frame.

The model keeps each step's results for 300 s, so the episode is read and
recorded right after it ends.

The binary comes from `REACTOR_ROBOT_CLI`, or from `target/release` or
`target/debug` at the repository root, built with its `export` feature:
`cargo build -p reactor-robot-ffi --release --features export`.
"""

from __future__ import annotations

import asyncio
import json
import os
import struct
import subprocess
from pathlib import Path
from typing import Any

import av
import pytest
from conftest import API_KEY, ROBOT_EPISODES_API_URL, ROBOT_LOCAL, pace_session_create, wait_until

from reactor_robot import Actions, EpisodeStep, Robot

MODEL_NAME = os.environ.get("REACTOR_ROBOT_EPISODES_MODEL_NAME", "reactor/robot-echo-episodes")
CAMERA = "scene"
WIDTH, HEIGHT = 64, 48
HZ = 30
TASK = "pick the cube"
# Enough steps to make a dataset of, few enough to arrive in seconds.
WANTED_ACTIONS = 8
TIMEOUT_S = 90.0
REPO_ROOT = Path(__file__).resolve().parents[5]

PARQUET_MAGIC = b"PAR1"
MCAP_MAGIC = b"\x89MCAP0\r\n"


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
        "no reactor-robot binary: run "
        "`cargo build -p reactor-robot-ffi --release --features export` "
        "or set REACTOR_ROBOT_CLI"
    )


def _frame(seq: int) -> bytes:
    """A solid RGB8 frame whose colour changes with `seq`."""
    return bytes((seq % 256, (seq * 7) % 256, (seq * 13) % 256)) * (WIDTH * HEIGHT)


def _boxes(data: bytes, start: int = 0, end: int | None = None) -> dict[bytes, tuple[int, int]]:
    """The MP4 boxes in `data[start:end]`, by type, as their payload's range."""
    end = len(data) if end is None else end
    found: dict[bytes, tuple[int, int]] = {}
    at = start
    while at + 8 <= end:
        size, kind = struct.unpack(">I4s", data[at : at + 8])
        header = 8
        if size == 1:
            (size,) = struct.unpack(">Q", data[at + 8 : at + 16])
            header = 16
        elif size == 0:
            size = end - at
        assert size >= header and at + size <= end, f"box {kind!r} runs past its parent"
        found.setdefault(kind, (at + header, at + size))
        at += size
    return found


def _mp4_video_samples(path: Path) -> int:
    """How many samples the first video track of the MP4 file at `path` holds."""
    data = path.read_bytes()
    top = _boxes(data)
    assert b"ftyp" in top and b"moov" in top and b"mdat" in top, sorted(top)
    box = top[b"moov"]
    for kind in (b"trak", b"mdia", b"minf", b"stbl", b"stsz"):
        box = _boxes(data, *box)[kind]
    _, _, count = struct.unpack(">IIi", data[box[0] : box[0] + 12])
    return count


def _export(cli: Path, recording: Path, fmt: str, out: Path) -> dict[str, Any]:
    run = subprocess.run(
        [str(cli), "export", str(recording), "--format", fmt, "--out", str(out)],
        capture_output=True,
        text=True,
        timeout=TIMEOUT_S,
    )
    assert run.returncode == 0, f"reactor-robot export exited {run.returncode}:\n{run.stderr}"
    (line,) = [json.loads(line) for line in run.stdout.splitlines() if line.strip()]
    assert line["event"] == "exported" and line["format"] == fmt
    return line


async def _steps_of(robot: Robot, episode_id: int, count: int) -> list[EpisodeStep]:
    """The episode's steps once `count` of them are saved: a step is listed
    only once its folder is whole."""
    steps: list[EpisodeStep] = []

    async def enough() -> None:
        nonlocal steps
        while True:
            steps = await robot.episode_steps(episode_id)
            if len(steps) >= count:
                return
            await asyncio.sleep(0.25)

    await asyncio.wait_for(enough(), timeout=TIMEOUT_S)
    return steps


async def test_an_episode_is_read_back_recorded_and_exported(tmp_path: Path) -> None:
    cli = _cli()
    await pace_session_create(ROBOT_EPISODES_API_URL)
    robot = await Robot(
        MODEL_NAME, API_KEY, api_url=ROBOT_EPISODES_API_URL, local=ROBOT_LOCAL, cameras=[CAMERA]
    ).connect()
    actions: list[Actions] = []
    sent: set[int] = set()
    robot.on_actions(actions.append)
    try:

        async def stream() -> None:
            seq = 0
            while True:
                with robot.capture() as cap:
                    cap.frame(CAMERA, _frame(seq), width=WIDTH, height=HEIGHT)
                    cap.state({"joints": [seq * 0.01, -seq * 0.01], "seq": seq})
                    sent.add(cap.capture_time_us)
                    robot.send(cap)
                seq += 1
                await asyncio.sleep(1 / HZ)

        streamer = asyncio.create_task(stream())
        try:
            episode = await asyncio.to_thread(robot.start_episode, task=TASK, seed=7)
            await wait_until(
                lambda: sum(a.episode_id == episode.id for a in actions) >= WANTED_ACTIONS,
                timeout=TIMEOUT_S,
            )
            assert await episode.end("success", "in the bin")
        finally:
            streamer.cancel()
            await asyncio.gather(streamer, return_exceptions=True)

        # What each step did, read back from the model's step results.
        steps = await _steps_of(robot, episode.id, WANTED_ACTIONS)
        numbers = [s.number for s in steps]
        assert numbers == sorted(numbers) and len(set(numbers)) == len(numbers)
        assert [s.episode_step for s in steps] == sorted(s.episode_step for s in steps)
        for step in steps:
            assert step.episode_id == episode.id
            assert step.task == TASK
            assert step.capture_time_us in sent, "a step observed a capture the robot sent"
            assert step.chunk, "every step computed a chunk"
            names = {f.name for f in step.files}
            assert {"step.json", "episode.json", "inputs.mp4", "state.json"} <= names, names
        stamps = {a.capture_time_us for a in actions if a.episode_id == episode.id}
        assert stamps & {s.capture_time_us for s in steps}, "the steps are those that acted"

        # Recorded to a directory that outlives the step results.
        recording = await episode.record(tmp_path / "episode")
        assert recording.steps[: len(numbers)] == numbers
        assert recording.cameras == [CAMERA]
        assert recording.episode["episode_id"] == episode.id
        assert recording.episode["task"] == TASK and recording.episode["seed"] == 7
        assert recording.episode["result"] == "success", "the recording knows how it ended"
        assert recording.episode["detail"] == "in the bin"
    finally:
        await asyncio.to_thread(robot.close)

    frames = len(recording.steps)

    # A LeRobot dataset: a row and a video frame per step.
    lerobot = tmp_path / "lerobot"
    exported = await asyncio.to_thread(_export, cli, recording.path, "lerobot", lerobot)
    assert (exported["episodes"], exported["frames"]) == (1, frames)
    assert exported["cameras"] == [CAMERA]
    info = json.loads((lerobot / "meta" / "info.json").read_text())
    assert info["total_frames"] == frames and info["total_episodes"] == 1
    assert info["features"][f"observation.images.{CAMERA}"]["dtype"] == "video"
    assert info["features"]["observation.state"]["names"] == ["joints.0", "joints.1", "seq"]
    tasks_jsonl = (lerobot / "meta" / "tasks.jsonl").read_text()
    tasks = [json.loads(line) for line in tasks_jsonl.splitlines() if line.strip()]
    assert tasks == [{"task_index": 0, "task": TASK}]
    parquet = (lerobot / "data" / "chunk-000" / "episode_000000.parquet").read_bytes()
    assert parquet[:4] == PARQUET_MAGIC and parquet[-4:] == PARQUET_MAGIC
    video = lerobot / "videos" / "chunk-000" / f"observation.images.{CAMERA}" / "episode_000000.mp4"
    assert _mp4_video_samples(video) == frames
    # An independent decoder plays it: every frame decodes.
    with av.open(str(video)) as container:
        decoded = sum(1 for _ in container.decode(video=0))
    assert decoded == frames, f"PyAV decoded {decoded} of the {frames} frames"

    # An MCAP file.
    mcap = tmp_path / "episode.mcap"
    exported = await asyncio.to_thread(_export, cli, recording.path, "mcap", mcap)
    assert exported["episodes"] == 1 and exported["cameras"] == [CAMERA]
    # The episode, then a step, a state and a frame for every step.
    assert exported["messages"] == 1 + 3 * frames
    data = mcap.read_bytes()
    assert data[:8] == MCAP_MAGIC and data[-8:] == MCAP_MAGIC
