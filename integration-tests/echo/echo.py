"""Echo for the SDK integration suites.

Loops the client's webcam and microphone back, with a video effect and an
optional overlay image. Every SDK's integration suite runs against this model,
served by a local ``reactor-runtime`` next to the test process, so a CI run
does not share capacity with any other run.

The client-facing surface is the contract the suites assert on: the commands
``set_effect``, ``set_intensity``, ``set_overlay_image``, ``get_status`` and
``get_streams``; the ``effect_changed``, ``status`` and ``streams`` messages;
the input tracks ``webcam`` and ``mic``; and the output tracks ``main_video``
and ``main_audio``. Whatever a client attaches to a webcam frame comes back on
the frame it produced, and every stream a client sends ``mic`` is counted by
its id, so ``get_streams`` says how much of each arrived and which ended.
Because the class leaves ``run()`` to the runtime, the same code serves a
stepped session too.
"""

from __future__ import annotations

import json
from pathlib import Path

import cv2
import numpy as np
from reactor_runtime import (
    ApplicationError,
    Audio,
    CommandError,
    InputField,
    InputFrame,
    InputState,
    MediaInput,
    ModelMessage,
    Output,
    ReactorApp,
    ReadMode,
    StepOutcome,
    TrackPayload,
    UploadedFile,
    Video,
    event,
    session_ended,
)

SAMPLE_RATE = 48_000
FPS = 30
EFFECTS = ["none", "grayscale", "sepia", "edges", "invert", "blur", "pixelate"]

# The most audio one step carries: two video frames' worth. A burst after a
# client-side pause is trimmed from the head so playback stays in sync.
_MAX_AUDIO_SAMPLES = int(2.0 / FPS * SAMPLE_RATE)

_SEPIA = np.array(
    [[0.272, 0.534, 0.131], [0.349, 0.686, 0.168], [0.393, 0.769, 0.189]],
    dtype=np.float32,
)


class EchoMedia(MediaInput):
    webcam: Video
    mic: Audio


class EchoOutput(Output):
    main_video: Video
    main_audio: Audio


class EffectChanged(ModelMessage):
    """Sent when the effect or the intensity changes."""

    effect: str
    intensity: float


class Status(ModelMessage):
    """The reply to ``get_status``."""

    effect: str
    intensity: float


class Streams(ModelMessage):
    """The reply to ``get_streams``: the samples read from each stream on
    ``mic``, by stream id, at the track's rate, and the ids whose end frame
    came, in the order they ended."""

    samples: dict[str, int]
    ended: list[str]


class EchoState(InputState):
    # set_effect and set_intensity below replace the generated setters, so a
    # stepped request's `state` reaches these fields by name.
    effect: str = InputField(default="none", choices=EFFECTS)
    intensity: float = InputField(default=1.0, ge=0.0, le=1.0)

    _overlay: np.ndarray | None = None
    _overlay_strength: float = 0.5
    _audio: np.ndarray | None = None
    _metadata: object = None
    _stream_samples: dict[str, int] | None = None
    _ended_streams: list[str] | None = None


class Echo(ReactorApp):
    media: EchoMedia
    state: EchoState
    fps = FPS

    def load(self, config_path: Path | None) -> None:
        """Nothing to load: the effects are OpenCV and NumPy."""

    @session_ended
    async def on_session_ended(self) -> None:
        self.state._overlay = None
        self.state._stream_samples = None
        self.state._ended_streams = None

    async def process_input(self) -> np.ndarray:
        frames = self.media.webcam.try_read(1)
        if frames is None:
            raise ApplicationError("waiting for a webcam frame")
        chunks = _take(self.media.mic)
        self._count_streams(chunks)
        self.state._audio = _joined(chunks)
        self.state._metadata = frames[0].metadata
        return frames[0].data

    def _count_streams(self, chunks: list[InputFrame]) -> None:
        """Count the samples of every chunk a stream sent, by its stream id."""
        for chunk in chunks:
            if not chunk.metadata:
                continue
            tag = json.loads(chunk.metadata)
            stream_id = tag.get("stream_id") if isinstance(tag, dict) else None
            if stream_id is None:
                continue
            samples = self.state._stream_samples or {}
            samples[stream_id] = samples.get(stream_id, 0) + chunk.data.size
            self.state._stream_samples = samples
            if tag.get("ended"):
                self.state._ended_streams = [*(self.state._ended_streams or []), stream_id]

    def generate(self, frame: np.ndarray) -> np.ndarray:
        out = apply_effect(frame, self.state.effect, self.state.intensity)
        if self.state._overlay is not None:
            out = blend(out, self.state._overlay, self.state._overlay_strength)
        return out

    async def process_output(self, outcome: StepOutcome) -> EchoOutput:
        if outcome.error is not None:
            raise outcome.error
        audio = self.state._audio if self.state._audio is not None else _silence()
        return EchoOutput(
            main_video=TrackPayload(outcome.result, metadata=self.state._metadata),
            main_audio=audio,
        )

    @event(name="set_effect", description="Video effect to apply")
    async def set_effect(
        self,
        effect: str = InputField(default="none", choices=EFFECTS),
    ) -> None:
        self.state.effect = effect
        await self.send(EffectChanged(effect=self.state.effect, intensity=self.state.intensity))

    @event(name="set_intensity", description="Effect intensity (0=none, 1=full)")
    async def set_intensity(
        self,
        intensity: float = InputField(default=1.0, ge=0.0, le=1.0),
    ) -> None:
        self.state.intensity = intensity
        await self.send(EffectChanged(effect=self.state.effect, intensity=self.state.intensity))

    @event(
        name="set_overlay_image",
        description=(
            "Set overlay image with strength. Fails with `invalid_image`, and clears "
            "the overlay, when the file is not an image or cannot be decoded."
        ),
    )
    async def set_overlay_image(
        self,
        overlay_image: UploadedFile,
        overlay_strength: float = InputField(
            default=0.5, ge=0.0, le=1.0, description="Overlay opacity"
        ),
    ) -> None:
        self.state._overlay_strength = overlay_strength
        if not overlay_image.mime_type.startswith("image/"):
            self.state._overlay = None
            raise CommandError("invalid_image", "The overlay must be an image.")
        img = cv2.imdecode(np.frombuffer(overlay_image.data, dtype=np.uint8), cv2.IMREAD_COLOR)
        if img is None:
            self.state._overlay = None
            raise CommandError("invalid_image", "The overlay image could not be decoded.")
        self.state._overlay = cv2.cvtColor(img, cv2.COLOR_BGR2RGB)

    @event(
        name="get_status",
        description="Returns `status` with the currently active effect and intensity.",
    )
    async def get_status(self) -> Status:
        return Status(effect=self.state.effect, intensity=self.state.intensity)

    @event(
        name="get_streams",
        description=(
            "Returns `streams`: the samples read from each stream on `mic`, by "
            "stream id, and the streams that ended."
        ),
    )
    async def get_streams(self) -> Streams:
        return Streams(
            samples=dict(self.state._stream_samples or {}),
            ended=list(self.state._ended_streams or []),
        )


def apply_effect(frame: np.ndarray, effect: str, intensity: float) -> np.ndarray:
    """Apply *effect* to an RGB frame, blended with the original by *intensity*."""
    if effect == "none" or intensity == 0.0:
        return frame
    if effect == "grayscale":
        processed = cv2.cvtColor(cv2.cvtColor(frame, cv2.COLOR_RGB2GRAY), cv2.COLOR_GRAY2RGB)
    elif effect == "sepia":
        processed = np.clip(cv2.transform(frame, _SEPIA), 0, 255).astype(np.uint8)
    elif effect == "edges":
        edges = cv2.Canny(cv2.cvtColor(frame, cv2.COLOR_RGB2GRAY), 50, 150)
        processed = cv2.cvtColor(edges, cv2.COLOR_GRAY2RGB)
    elif effect == "invert":
        processed = np.subtract(255, frame)
    elif effect == "blur":
        k = max(1, int(21 * intensity) | 1)
        return frame if k <= 1 else cv2.GaussianBlur(frame, (k, k), 0)
    elif effect == "pixelate":
        h, w = frame.shape[:2]
        p = max(2, int(32 * intensity))
        small = cv2.resize(frame, (max(1, w // p), max(1, h // p)), interpolation=cv2.INTER_LINEAR)
        return cv2.resize(small, (w, h), interpolation=cv2.INTER_NEAREST)
    else:
        return frame
    if intensity >= 1.0:
        return processed
    return cv2.addWeighted(frame, 1.0 - intensity, processed, intensity, 0).astype(np.uint8)


def blend(frame: np.ndarray, overlay: np.ndarray, alpha: float) -> np.ndarray:
    """Draw *overlay*, resized to the frame, over it at opacity *alpha*."""
    h, w = frame.shape[:2]
    resized = cv2.resize(overlay, (w, h), interpolation=cv2.INTER_LINEAR)
    return cv2.addWeighted(frame, 1.0 - alpha, resized, alpha, 0).astype(np.uint8)


def _take(mic) -> list[InputFrame]:
    """Take every queued mic chunk, in arrival order."""
    chunks: list[InputFrame] = []
    while (more := mic.try_read(1, mode=ReadMode.FIFO)) is not None:
        chunks.extend(more)
    return chunks


def _joined(chunks: list[InputFrame]) -> np.ndarray:
    """The chunks' samples as one ``(1, N)`` array, the oldest trimmed to fit."""
    chunks = list(chunks)
    total = sum(c.data.size for c in chunks)
    while chunks and total > _MAX_AUDIO_SAMPLES:
        total -= chunks.pop(0).data.size
    if not chunks:
        return _silence()
    return np.concatenate(
        [np.ascontiguousarray(c.data, dtype=np.int16).ravel() for c in chunks]
    ).reshape(1, -1)


def _silence() -> np.ndarray:
    return np.zeros((1, 0), dtype=np.int16)
