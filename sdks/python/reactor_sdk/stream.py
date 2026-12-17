"""Streams: runs of frames to one input track, each with a start and an end.

Experimental: streams may change in a minor release.

A stream is sent on the data channel as fast as the client has its frames — one
reply of speech, say, which a talking-avatar model renders as it arrives — and
the model reads every frame tagged with the stream's id, then an end frame::

    with reactor.track("agent_audio").open_stream() as reply:
        for chunk in tts.synthesize(text):  # int16 PCM, as it is generated
            reply.write(chunk, sample_rate=24000)
    # leaving the block ends the stream

The runtime takes streams on every input track of reactor-runtime 3.13.0 or
later, in streamed and stepped sessions; in a stepped session a stream's frames
keep their place among the steps sent around them.
"""

from __future__ import annotations

import ctypes
from typing import TYPE_CHECKING, Any, overload

from ._media import _is_array
from .errors import error_from_payload

if TYPE_CHECKING:  # pragma: no cover - types only
    from types import TracebackType

    import numpy as np
    from numpy.typing import NDArray

    from .track import TrackKind


class InputStream:
    """A stream on one input track. Obtain one from :meth:`Track.open_stream`.

    Experimental: may change in a minor release.

    The first :meth:`write` starts the stream, and an audio stream's format —
    its sample rate and channel count — holds for every later write.
    :meth:`end` ends it; so does leaving a ``with`` block, and so does the
    stream's connection closing, after which a write raises
    `InvalidStateError`. A write that fails raises and sends nothing.

    When the runtime refuses the stream (a fifth stream open on the track, or a
    track another client holds), the client's error event reports
    `StreamRefusedError` naming the stream's :attr:`id`, and every later write
    and :meth:`end` raises it.

    :meth:`close` releases the stream, ending it first when it sent frames and
    has not ended; a stream that is garbage collected is closed the same way.
    """

    def __init__(self, lib: Any, pointer: int, track_name: str, kind: TrackKind) -> None:
        # The library the stream was opened on, kept so every call reaches the
        # same one, and so it outlives the stream's last call.
        self._lib = lib
        self._pointer: int | None = pointer
        self._track_name = track_name
        self._kind = kind
        raw_id = lib.reactor_input_stream_id(ctypes.c_void_p(pointer))
        self._id = raw_id.decode() if raw_id else ""

    @property
    def id(self) -> str:
        """The stream's id, as the model reads it in each frame's metadata and as
        a `StreamRefusedError` names it."""
        return self._id

    @property
    def track_name(self) -> str:
        """The input track the stream feeds."""
        return self._track_name

    def __repr__(self) -> str:
        state = "closed" if self._pointer is None else "open"
        return f"<InputStream {self._id!r} on {self._track_name!r} {state}>"

    @overload
    def write(
        self,
        data: NDArray[np.int16] | bytes,
        *,
        sample_rate: int = ...,
        num_channels: int = ...,
        samples_per_channel: int | None = ...,
    ) -> None: ...

    @overload
    def write(
        self,
        data: NDArray[np.uint8] | bytes,
        *,
        width: int | None = ...,
        height: int | None = ...,
        capture_time_us: int | None = ...,
    ) -> None: ...

    def write(
        self,
        data: Any,
        *,
        sample_rate: int = 48000,
        num_channels: int = 1,
        samples_per_channel: int | None = None,
        width: int | None = None,
        height: int | None = None,
        capture_time_us: int | None = None,
    ) -> None:
        """Send one piece of the stream, at once. Its shape follows the track's
        kind, as :meth:`Track.push_frame`'s does.

        **Audio.** Interleaved int16 PCM, as bytes or a ``numpy`` int16 array,
        from 8000 to 192000 Hz with 1 to 8 channels. The runtime mixes it to mono
        and resamples it to the track's rate. A piece larger than one
        data-channel message is sent as several::

            reply.write(pcm, sample_rate=24000, num_channels=1)

        **Video.** An RGB ``numpy`` array of shape ``(height, width, 3)``, a BGRA
        one of shape ``(height, width, 4)``, or BGRA bytes with `width` and
        `height`, stamped with `capture_time_us` when given. A picture is sent
        in one data-channel message and cannot be split. The model reads the
        stream's metadata on it; a stream's frames carry no tag of their own.

        Raises `InvalidStateError` for a format the stream cannot take (out of
        range, or different from the first write's), a stream that has ended or
        whose connection closed; `StreamRefusedError` for a refused stream;
        `MessageTooLargeError` for a picture larger than one message;
        `DisconnectedError` while the session is not ready.
        """
        pointer = self._require_open("write()")
        lib = self._lib
        if self._kind == "audio":
            if width is not None or height is not None or capture_time_us is not None:
                raise TypeError(
                    f"write(): stream {self._id!r} feeds audio track "
                    f"{self._track_name!r}; width, height and capture_time_us are "
                    f"for a video stream"
                )
            pcm = data.tobytes() if _is_array(data) else bytes(data)
            if num_channels < 1:
                raise ValueError(f"write(): num_channels must be positive, got {num_channels}")
            if samples_per_channel is None:
                samples_per_channel = len(pcm) // 2 // num_channels
            if samples_per_channel < 0 or len(pcm) != samples_per_channel * num_channels * 2:
                raise ValueError(
                    "write(): audio PCM length must match samples_per_channel and num_channels"
                )
            samples = (ctypes.c_int16 * (len(pcm) // 2)).from_buffer_copy(pcm)
            error = lib.reactor_input_stream_write_audio(
                ctypes.c_void_p(pointer),
                samples,
                ctypes.c_uint32(samples_per_channel),
                ctypes.c_uint32(sample_rate),
                ctypes.c_uint32(num_channels),
            )
        else:
            from .track import _as_bgra

            bgra, actual_width, actual_height = _as_bgra(data, width, height, self._track_name)
            pixels = (ctypes.c_uint8 * len(bgra)).from_buffer_copy(bgra)
            error = lib.reactor_input_stream_write_video(
                ctypes.c_void_p(pointer),
                pixels,
                ctypes.c_size_t(len(bgra)),
                ctypes.c_uint32(actual_width),
                ctypes.c_uint32(actual_height),
                ctypes.c_int(capture_time_us is not None),
                ctypes.c_int64(capture_time_us or 0),
            )
        _raise_if_error(lib, error)

    def end(self) -> None:
        """End the stream: the model reads its end frame after its last one.

        A stream that sent nothing, or has ended, returns and sends nothing.
        Raises `StreamRefusedError` for a refused stream, and `DisconnectedError`
        while the session is not ready, leaving the stream open.
        """
        pointer = self._require_open("end()")
        _raise_if_error(self._lib, self._lib.reactor_input_stream_end(ctypes.c_void_p(pointer)))

    def close(self) -> None:
        """Release the stream, ending it first, best effort, when it sent frames
        and has not ended. Closing a closed stream does nothing."""
        pointer, self._pointer = self._pointer, None
        if pointer is not None:
            self._lib.reactor_input_stream_free(ctypes.c_void_p(pointer))

    def __enter__(self) -> InputStream:
        return self

    def __exit__(
        self,
        exc_type: type[BaseException] | None,
        exc: BaseException | None,
        tb: TracebackType | None,
    ) -> None:
        try:
            if exc_type is None:
                self.end()
        finally:
            self.close()

    def __del__(self) -> None:
        try:
            self.close()
        except Exception:  # noqa: BLE001 - a finalizer has nobody to raise to
            pass

    def _require_open(self, action: str) -> int:
        if self._pointer is None:
            raise RuntimeError(f"{action}: stream {self._id!r} is closed")
        return self._pointer


def _raise_if_error(lib: Any, error: int | None) -> None:
    """Raise the error object a stream call returned, freeing it."""
    if not error:
        return
    try:
        raw = ctypes.cast(error, ctypes.c_char_p).value
    finally:
        lib.reactor_free_string(ctypes.c_void_p(error))
    raise error_from_payload(raw)
