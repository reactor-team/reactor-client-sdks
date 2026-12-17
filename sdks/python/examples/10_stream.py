#!/usr/bin/env python3
"""10 · Streams — a run of audio with a start and an end. Experimental.

A stream sends one input track a run of frames on the data channel, as fast as
you have them, with an explicit end: one reply of speech, say, that a
talking-avatar model starts rendering before the whole reply has arrived. The
model reads every frame tagged with the stream's id, then an end frame, so it
never has to guess where a reply stops from silence.

A stream needs no `publish()`. It needs reactor-runtime 3.13.0 or later, which
takes streams on every input track; on an older runtime `open_stream()` raises.

    REACTOR_MODEL=owner/model uv run python examples/10_stream.py

Set REACTOR_INPUT_TRACK to the model's input audio track (default `agent_audio`).
This sends two replies of a tone, each written in 100 ms pieces as fast as the
SDK takes them.

Docs: https://docs.reactor.inc/concepts/tracks
"""

from __future__ import annotations

import asyncio
import math
import os
import sys
from array import array

from reactor_sdk import DEFAULT_API_URL, Reactor

API_KEY = os.environ.get("REACTOR_API_KEY")
MODEL = os.environ.get("REACTOR_MODEL")
INPUT_TRACK = os.environ.get("REACTOR_INPUT_TRACK", "agent_audio")
RATE = 24000
PIECE = RATE // 10  # 100 ms of samples


def tone(hz: float, seconds: float) -> bytes:
    """Mono int16 PCM of a sine at `hz`."""
    count = int(RATE * seconds)
    samples = (int(8000 * math.sin(2 * math.pi * hz * i / RATE)) for i in range(count))
    return array("h", samples).tobytes()


async def main() -> None:
    if not MODEL:
        sys.exit("set REACTOR_MODEL to a model with an input audio track, as owner/name")
    if not API_KEY and os.environ.get("REACTOR_LOCAL") != "1":
        sys.exit("set REACTOR_API_KEY — https://www.reactor.inc/account/api-keys")

    reactor = Reactor(
        model_name=MODEL,
        api_key=API_KEY,
        api_url=os.environ.get("REACTOR_API_URL", DEFAULT_API_URL),
        local=os.environ.get("REACTOR_LOCAL") == "1",
    )

    @reactor.on_error
    def failed(error: Exception) -> None:
        # A refused stream arrives here as a StreamRefusedError naming it.
        print(f"error: {error}")

    async with reactor:
        await reactor.connect()
        print(f"session: {reactor.session_id}")

        # docs:start stream-audio
        track = reactor.track(INPUT_TRACK)
        for hz in (440.0, 660.0):
            with track.open_stream() as reply:
                pcm = tone(hz, 2.0)
                for start in range(0, len(pcm), PIECE * 2):
                    reply.write(pcm[start : start + PIECE * 2], sample_rate=RATE)
                print(f"sent {reply.id}: 2 s at {hz:.0f} Hz")
            # Leaving the block ended the stream: the model reads its end frame.
        # docs:end stream-audio

        await asyncio.sleep(5)


if __name__ == "__main__":
    asyncio.run(main())
