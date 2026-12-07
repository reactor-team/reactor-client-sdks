#!/usr/bin/env python3
"""00 · Quickstart — the script the docs quickstart shows, kept here so CI checks it.

FastH3-Omni generates an eight-second clip with sound, then streams it. This
receives the video frames as NumPy arrays and prints their shape; the audio on
`main_audio` is not received. Runs until interrupted.

    export REACTOR_API_KEY=rk_...
    uv run python examples/00_quickstart.py

Docs: https://docs.reactor.inc/quickstart
      https://docs.reactor.inc/model-api-reference/fast-h3-omni/overview
"""

# docs:start quickstart
import asyncio
import os

from reactor_sdk import Reactor, ReactorStatus


async def main():
    reactor = Reactor(
        model_name="reactor/fast-h3-omni",
        api_key=os.environ["REACTOR_API_KEY"],
    )

    # Subscribe before enabling playback so the first frames are received.
    @reactor.on_status(ReactorStatus.READY)
    async def on_ready(status):
        output = reactor.track("main_video")

        @output.on_frame
        def on_frame(frame):
            # (H, W, 3) uint8 RGB
            print(f"Frame: {frame.shape}")

        await reactor.send_command("set_autoplay", {"enabled": True})
        await reactor.send_command(
            "enqueue",
            {
                "prompt": (
                    "A river winds through an alpine valley. "
                    "The camera glides forward as water rushes and birds call."
                ),
                "seconds": 8,
            },
        )

    # Disconnects on the way out, Ctrl-C included: a client that goes away
    # without disconnecting leaves the session running.
    async with reactor:
        await reactor.connect()
        await asyncio.Event().wait()  # run until interrupted


asyncio.run(main())
# docs:end quickstart
