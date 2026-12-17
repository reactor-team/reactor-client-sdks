"""
Reactor Python SDK — ctypes wrapper over libreactor_ffi.

Example::

    import asyncio
    from reactor_sdk import Reactor

    async def main():
        async with Reactor("my-model", jwt="...") as r:
            r.on("message", lambda msg: print("msg:", msg))
            await r.connect()
            await r.send_command("hello", {"text": "hi"})
            await asyncio.sleep(10)

    asyncio.run(main())
"""

from importlib.metadata import PackageNotFoundError, version

try:
    __version__: str = version("reactor-sdk")
except PackageNotFoundError:
    __version__ = "0.0.0.dev"

from ._auth import AuthError, fetch_jwt
from ._media import time_micros
from ._recording import download_clip
from ._stats import CandidatePair, ConnectionStats, InboundStream, OutboundStream
from ._step import EncodedFrame, StepCommand, StepFile, StepFrame, StepResult, StepTrackOutput
from .client import (
    DEFAULT_API_URL,
    LOCAL_API_URL,
    Clip,
    FileRef,
    Reactor,
    ReactorStatus,
)
from .errors import (
    AbortedError,
    BadRequestError,
    ConflictError,
    DataChannelChunkingRequiredError,
    DecodeError,
    DisconnectedError,
    GenerationModeMismatchError,
    InvalidStateError,
    MessageTooLargeError,
    NetworkError,
    NotFoundError,
    RateLimitedError,
    ReactorError,
    RecorderDisabledError,
    RequestTimeoutError,
    ServerError,
    SessionTerminalError,
    StepCommandFailedError,
    StepNotReadyError,
    StepRefusedError,
    StepResultTooLargeError,
    StepSessionEndedError,
    StreamRefusedError,
    TransportError,
    UnauthorizedError,
    UnsupportedFrameEncodingError,
    VersionMismatchError,
)
from .stream import InputStream
from .track import Track, TrackDirection, TrackKind, TrackList

__all__ = [
    "Reactor",
    "ReactorStatus",
    "Track",
    "TrackKind",
    "TrackDirection",
    "TrackList",
    "InputStream",
    "Clip",
    "FileRef",
    # What get_stats() answers with.
    "ConnectionStats",
    "InboundStream",
    "OutboundStream",
    "CandidatePair",
    # Stepped generation: what step() takes and answers with.
    "StepCommand",
    "EncodedFrame",
    "StepResult",
    "StepTrackOutput",
    "StepFrame",
    "StepFile",
    # Failures, and the `on_error` event payload — the same class. `ReactorError`
    # is the base of every one below it, so catching it still catches everything.
    "ReactorError",
    "NetworkError",
    "UnauthorizedError",
    "NotFoundError",
    "DisconnectedError",
    "ConflictError",
    "RateLimitedError",
    "BadRequestError",
    "ServerError",
    "VersionMismatchError",
    "DecodeError",
    "InvalidStateError",
    "SessionTerminalError",
    "MessageTooLargeError",
    "TransportError",
    "RequestTimeoutError",
    "AbortedError",
    "RecorderDisabledError",
    "GenerationModeMismatchError",
    "DataChannelChunkingRequiredError",
    "UnsupportedFrameEncodingError",
    "StepRefusedError",
    "StepNotReadyError",
    "StepResultTooLargeError",
    "StepCommandFailedError",
    "StepSessionEndedError",
    "StreamRefusedError",
    "AuthError",
    "fetch_jwt",
    "download_clip",
    # The clock a capture time is read in (see Track.push_frame).
    "time_micros",
    "DEFAULT_API_URL",
    "LOCAL_API_URL",
    "__version__",
]
