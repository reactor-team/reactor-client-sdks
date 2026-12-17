"""`Track.open_stream` end to end: a stream written faster than real time to
`reactor/echo`'s `mic` reaches the model whole, with its end, and a fifth stream
open on the track at once is refused.

`reactor/echo` counts what each stream sent `mic`, by stream id, and answers
`get_streams` with it (`integration-tests/echo/echo.py`). Like every echo read
of `mic`, that happens on a `webcam` tick, so `webcam` is pumped throughout.
Streams need reactor-runtime 3.13.0 or later; against an echo on an older
runtime, or one without `get_streams`, these skip.
"""

from __future__ import annotations

import asyncio
from typing import Any

import pytest
from conftest import sine_wave_samples, solid_rgb_frame, wait_until

from reactor_sdk import InputStream, InvalidStateError, Reactor, ReactorError, StreamRefusedError

WIDTH, HEIGHT = 64, 64
FPS = 30
STREAM_RATE = 24_000
TRACK_RATE = 48_000  # echo's `mic`
PIECE = STREAM_RATE // 10  # 100 ms


async def _pump_video(track: Any, *, seconds: float) -> None:
    frame = solid_rgb_frame(WIDTH, HEIGHT, (20, 20, 20))
    end = asyncio.get_running_loop().time() + seconds
    while asyncio.get_running_loop().time() < end:
        track.push_frame(frame)
        await asyncio.sleep(1 / FPS)


def _open(reactor: Reactor) -> InputStream:
    try:
        return reactor.track("mic").open_stream()
    except InvalidStateError as error:
        if "takes no streams" in str(error):
            pytest.skip(f"echo's runtime takes no streams: {error}")
        raise


async def _streams(reactor: Reactor) -> dict[str, Any]:
    try:
        reply = await reactor.send_command("get_streams", {})
    except ReactorError as error:
        pytest.skip(f"echo predates get_streams: {error}")
    assert reply is not None and reply["type"] == "streams", reply
    return reply["data"]


async def test_a_stream_reaches_the_model_whole_with_its_end(reactor: Reactor) -> None:
    webcam = await reactor.publish_track("webcam")
    pump = asyncio.ensure_future(_pump_video(webcam, seconds=30.0))
    try:
        stream = _open(reactor)
        tone = sine_wave_samples(STREAM_RATE // 2, sample_rate=STREAM_RATE)  # 0.5 s
        # Written as fast as the SDK takes it: five 100 ms pieces, then the end.
        with stream:
            for start in range(0, len(tone), PIECE):
                stream.write(tone[start : start + PIECE], sample_rate=STREAM_RATE)

        seen: dict[str, Any] = {}

        async def ended() -> bool:
            seen.update(await _streams(reactor))
            return stream.id in seen["ended"]

        deadline = asyncio.get_running_loop().time() + 15.0
        while not await ended():
            assert asyncio.get_running_loop().time() < deadline, f"no end frame: {seen}"
            await asyncio.sleep(0.2)

        # Resampled to the track's rate and cut into 10 ms frames: at most one
        # frame's worth either side of half a second.
        assert abs(seen["samples"][stream.id] - TRACK_RATE // 2) <= TRACK_RATE // 100, seen
    finally:
        pump.cancel()
        webcam.unpublish()


async def test_a_fifth_open_stream_on_a_track_is_refused(reactor: Reactor) -> None:
    refusals: list[ReactorError] = []
    reactor.on_error(refusals.append)
    tone = sine_wave_samples(PIECE, sample_rate=STREAM_RATE)

    streams = [_open(reactor) for _ in range(5)]
    try:
        for stream in streams:
            stream.write(tone, sample_rate=STREAM_RATE)
        fifth = streams[4]

        await wait_until(
            lambda: any(isinstance(e, StreamRefusedError) for e in refusals), timeout=10.0
        )
        with pytest.raises(StreamRefusedError):
            fifth.write(tone, sample_rate=STREAM_RATE)
        for stream in streams[:4]:
            stream.end()
    finally:
        for stream in streams:
            stream.close()
