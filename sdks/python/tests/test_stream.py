"""Tests for `InputStream`, and `Track.open_stream` that opens one.

No native library is needed: the stream functions are faked, recording what
crosses the boundary and answering errors from real C memory, so the
cast-and-free path a real error takes runs here too.
"""

from __future__ import annotations

import ctypes
import gc
import json

import numpy as np
import pytest

from reactor_sdk import (
    InputStream,
    InvalidStateError,
    Reactor,
    StreamRefusedError,
    _ffi,
)
from reactor_sdk.stream import _raise_if_error

DECLARED = [
    {"name": "mic", "kind": "audio", "direction": "sendonly", "streams": True},
    {"name": "camera", "kind": "video", "direction": "sendonly", "streams": True},
    {"name": "output", "kind": "video", "direction": "recvonly"},
]

STREAM = 555


class _FakeLib:
    """The track getters and the stream functions a stream uses."""

    def __init__(self) -> None:
        self._buffers: list[ctypes.Array] = []
        self.freed: list[int] = []
        self.calls: list[tuple] = []
        self.open_error: dict | None = None
        self.write_error: dict | None = None
        self.end_error: dict | None = None
        self.id = ctypes.create_string_buffer(b"stream-1")

    def _string(self, payload: object) -> int:
        buffer = ctypes.create_string_buffer(json.dumps(payload).encode())
        self._buffers.append(buffer)
        return ctypes.cast(buffer, ctypes.c_void_p).value or 0

    def reactor_tracks(self, _handle: object) -> int:
        return self._string(DECLARED)

    def reactor_paused_tracks(self, _handle: object) -> int:
        return self._string([])

    def reactor_free_string(self, ptr: object) -> None:
        self.freed.append(getattr(ptr, "value", ptr))

    def reactor_open_stream(self, _handle: object, track: bytes, error_out: object) -> int:
        self.calls.append(("open", track.decode()))
        if self.open_error is not None:
            error_out._obj.value = self._string(self.open_error)  # type: ignore[attr-defined]
            return 0
        return STREAM

    def reactor_input_stream_id(self, stream: object) -> bytes:
        assert stream.value == STREAM  # type: ignore[attr-defined]
        return self.id.value

    def reactor_input_stream_write_audio(
        self, stream: object, data: object, samples: object, rate: object, channels: object
    ) -> int:
        count = samples.value * channels.value  # type: ignore[attr-defined]
        self.calls.append(
            (
                "audio",
                list(data[:count]),  # type: ignore[index]
                samples.value,  # type: ignore[attr-defined]
                rate.value,  # type: ignore[attr-defined]
                channels.value,  # type: ignore[attr-defined]
            )
        )
        return 0 if self.write_error is None else self._string(self.write_error)

    def reactor_input_stream_write_video(
        self,
        stream: object,
        data: object,
        length: object,
        width: object,
        height: object,
        has_capture_time: object,
        capture_time_us: object,
    ) -> int:
        self.calls.append(
            (
                "video",
                bytes(data[: length.value]),  # type: ignore[index, attr-defined]
                width.value,  # type: ignore[attr-defined]
                height.value,  # type: ignore[attr-defined]
                capture_time_us.value if has_capture_time.value else None,  # type: ignore[attr-defined]
            )
        )
        return 0 if self.write_error is None else self._string(self.write_error)

    def reactor_input_stream_end(self, stream: object) -> int:
        self.calls.append(("end",))
        return 0 if self.end_error is None else self._string(self.end_error)

    def reactor_input_stream_free(self, stream: object) -> None:
        self.calls.append(("free", stream.value))  # type: ignore[attr-defined]


def _connected(monkeypatch: pytest.MonkeyPatch) -> tuple[Reactor, _FakeLib]:
    reactor = Reactor("m")
    reactor._handle = 1234
    lib = _FakeLib()
    monkeypatch.setattr("reactor_sdk.client.get_lib", lambda: lib)
    return reactor, lib


def _refused(stream_id: str = "stream-1") -> dict:
    return {
        "code": "stream_refused",
        "message": f"the runtime refused stream '{stream_id}' on track 'mic'",
        "recoverable": False,
        "track": "mic",
        "stream_id": stream_id,
    }


class TestOpen:
    def test_an_input_track_opens_a_stream_without_being_published(
        self, monkeypatch: pytest.MonkeyPatch
    ) -> None:
        reactor, lib = _connected(monkeypatch)
        track = reactor.track("mic")
        assert not track.published

        stream = track.open_stream()

        assert isinstance(stream, InputStream)
        assert stream.id == "stream-1"
        assert stream.track_name == "mic"
        assert lib.calls == [("open", "mic")]

    def test_an_output_track_is_refused_before_the_library_is_asked(
        self, monkeypatch: pytest.MonkeyPatch
    ) -> None:
        reactor, lib = _connected(monkeypatch)
        with pytest.raises(ValueError, match="recvonly"):
            reactor.track("output").open_stream()
        assert lib.calls == []

    def test_a_refusal_from_the_core_raises_typed_and_frees_its_message(
        self, monkeypatch: pytest.MonkeyPatch
    ) -> None:
        reactor, lib = _connected(monkeypatch)
        lib.open_error = {
            "code": "INVALID_STATE",
            "message": "the runtime takes no streams on 'mic'",
            "recoverable": False,
        }
        track = reactor.track("mic")
        lib.freed.clear()

        with pytest.raises(InvalidStateError, match="takes no streams"):
            track.open_stream()
        assert len(lib.freed) == 1

    def test_a_library_without_streams_says_to_rebuild_it(
        self, monkeypatch: pytest.MonkeyPatch
    ) -> None:
        reactor, lib = _connected(monkeypatch)
        monkeypatch.delattr(_FakeLib, "reactor_open_stream")
        with pytest.raises(RuntimeError, match="predates streams"):
            reactor.track("mic").open_stream()


class TestWrite:
    def test_audio_goes_out_with_its_format(self, monkeypatch: pytest.MonkeyPatch) -> None:
        reactor, lib = _connected(monkeypatch)
        stream = reactor.track("mic").open_stream()

        stream.write(np.array([1, -1, 2, -2], dtype=np.int16), sample_rate=24000, num_channels=2)
        stream.write(np.array([3, 4], dtype=np.int16).tobytes(), sample_rate=24000)

        assert lib.calls[1:] == [
            ("audio", [1, -1, 2, -2], 2, 24000, 2),
            ("audio", [3, 4], 2, 24000, 1),
        ]

    def test_audio_refuses_what_only_a_picture_has(self, monkeypatch: pytest.MonkeyPatch) -> None:
        reactor, lib = _connected(monkeypatch)
        stream = reactor.track("mic").open_stream()

        with pytest.raises(TypeError, match="for a video stream"):
            stream.write(b"\0\0", capture_time_us=1)
        with pytest.raises(ValueError, match="must match"):
            stream.write(b"\0\0\0", sample_rate=24000)
        assert lib.calls == [("open", "mic")]

    def test_a_picture_goes_out_as_bgra_with_its_capture_time(
        self, monkeypatch: pytest.MonkeyPatch
    ) -> None:
        reactor, lib = _connected(monkeypatch)
        stream = reactor.track("camera").open_stream()
        rgb = np.array([[[1, 2, 3], [4, 5, 6]]], dtype=np.uint8)

        stream.write(rgb, capture_time_us=42)
        stream.write(b"\x09\x08\x07\xff", width=1, height=1)

        assert lib.calls[1:] == [
            ("video", bytes([3, 2, 1, 255, 6, 5, 4, 255]), 2, 1, 42),
            ("video", bytes([9, 8, 7, 255]), 1, 1, None),
        ]

    def test_a_refused_stream_raises_stream_refused_and_frees_the_error(
        self, monkeypatch: pytest.MonkeyPatch
    ) -> None:
        reactor, lib = _connected(monkeypatch)
        stream = reactor.track("mic").open_stream()
        lib.write_error = _refused()
        lib.freed.clear()

        with pytest.raises(StreamRefusedError) as raised:
            stream.write(b"\0\0", sample_rate=24000)
        assert raised.value.code == "stream_refused"
        assert len(lib.freed) == 1


class TestLifetime:
    def test_a_with_block_ends_the_stream_then_releases_it(
        self, monkeypatch: pytest.MonkeyPatch
    ) -> None:
        reactor, lib = _connected(monkeypatch)
        with reactor.track("mic").open_stream() as stream:
            stream.write(b"\0\0", sample_rate=24000)

        assert [call[0] for call in lib.calls] == ["open", "audio", "end", "free"]

    def test_a_with_block_left_by_an_exception_only_releases_the_stream(
        self, monkeypatch: pytest.MonkeyPatch
    ) -> None:
        reactor, lib = _connected(monkeypatch)
        with pytest.raises(KeyError), reactor.track("mic").open_stream():
            raise KeyError("boom")

        assert [call[0] for call in lib.calls] == ["open", "free"]

    def test_an_end_that_fails_raises_and_still_releases_the_stream(
        self, monkeypatch: pytest.MonkeyPatch
    ) -> None:
        reactor, lib = _connected(monkeypatch)
        lib.end_error = _refused()
        with pytest.raises(StreamRefusedError), reactor.track("mic").open_stream():
            pass

        assert [call[0] for call in lib.calls] == ["open", "end", "free"]

    def test_a_closed_stream_refuses_calls_and_closes_once(
        self, monkeypatch: pytest.MonkeyPatch
    ) -> None:
        reactor, lib = _connected(monkeypatch)
        stream = reactor.track("mic").open_stream()
        stream.close()
        stream.close()

        with pytest.raises(RuntimeError, match="is closed"):
            stream.write(b"\0\0")
        with pytest.raises(RuntimeError, match="is closed"):
            stream.end()
        assert lib.calls == [("open", "mic"), ("free", STREAM)]

    def test_a_stream_nobody_holds_is_released(self, monkeypatch: pytest.MonkeyPatch) -> None:
        reactor, lib = _connected(monkeypatch)
        reactor.track("mic").open_stream()
        gc.collect()

        assert lib.calls == [("open", "mic"), ("free", STREAM)]


class TestRealLibrary:
    def test_the_library_exports_every_stream_function(self) -> None:
        assert _ffi.has_streams(_ffi.get_lib())

    def test_null_arguments_are_answered_not_crashed_on(self) -> None:
        lib = _ffi.get_lib()

        error = ctypes.c_void_p()
        assert not lib.reactor_open_stream(None, b"mic", ctypes.byref(error))
        with pytest.raises(InvalidStateError, match="no active handle"):
            _raise_if_error(lib, error.value)
        assert lib.reactor_input_stream_id(None) is None
        with pytest.raises(InvalidStateError, match="stream is null"):
            _raise_if_error(lib, lib.reactor_input_stream_end(None))
        lib.reactor_input_stream_free(None)
