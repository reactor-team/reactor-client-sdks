// A named media slot the model declared, and the frames that arrive on it.
//
//     auto video = reactor.track("main_video");     // by name, the way an app asks
//     auto frames = video.on_frame([&](const reactor::VideoFrame& frame) {
//       render(frame.bgra, frame.width, frame.height);
//     });
//
// One type for all four combinations of kind and direction, because the
// operations are the same operations. Ask for a track **by name** — listing and
// filtering is for discovering what a session declared, not for using it.
#pragma once

#include <cstddef>
#include <cstdint>
#include <functional>
#include <future>
#include <memory>
#include <optional>
#include <string>
#include <string_view>
#include <vector>

#include "reactor/subscription.hpp"

namespace reactor {

namespace detail {
class ClientImpl;
}  // namespace detail

/// A borrowed run of bytes.
///
/// What `std::span<const std::uint8_t>` would be, which C++17 does not have.
/// Deliberately not `std::basic_string_view<std::uint8_t>`: that needs
/// `char_traits<unsigned char>`, which the standard library provides only
/// temporarily and warns about, and these bytes are not text.
struct Bytes {
  const std::uint8_t* data = nullptr;
  std::size_t size = 0;

  bool empty() const noexcept { return size == 0; }
  const std::uint8_t* begin() const noexcept { return data; }
  /// `data` itself when there is nothing here — a frame without metadata leaves
  /// `data` null, and `nullptr + 0` is undefined behaviour even though no sane
  /// implementation minds and the range is empty either way.
  const std::uint8_t* end() const noexcept { return size == 0 ? data : data + size; }
};

/// A borrowed run of interleaved 16-bit PCM samples.
///
/// A length, not just a pointer, so `push_frame` can check it against the channel
/// count instead of trusting it — the FFI reads what it is told to read.
struct Samples {
  const std::int16_t* data = nullptr;
  std::size_t size = 0;

  bool empty() const noexcept { return size == 0; }
};

/// How a pushed video frame's pixels are laid out.
enum class PixelFormat : std::uint8_t {
  /// 4 bytes per pixel: B, G, R, A. What the native library takes, as it is.
  Bgra,
  /// 3 bytes per pixel: R, G, B, as decoders and image libraries tend to hand
  /// frames over. Converted to BGRA, opaque, before the push.
  Rgb,
};

/// What flows on a track.
enum class TrackKind : std::uint8_t { Video, Audio };

/// Which way it flows, from this client's point of view.
enum class TrackDirection : std::uint8_t {
  /// This client sends; the model receives. Needs `publish()` first.
  SendOnly,
  /// The model sends; this client receives.
  RecvOnly,
};

std::string_view to_string(TrackKind kind) noexcept;
std::string_view to_string(TrackDirection direction) noexcept;

/// The wire spellings, or nothing for a value this build does not recognise.
std::optional<TrackKind> track_kind_from_string(std::string_view text) noexcept;
std::optional<TrackDirection> track_direction_from_string(std::string_view text) noexcept;

/// The codecs an encoded step frame can carry. See `EncodedFrame`.
enum class VideoCodec : std::uint8_t {
  /// One H.264 access unit, Annex B: start codes, then its NAL units.
  H264,
};

/// The spellings: "h264".
std::string_view to_string(VideoCodec codec) noexcept;

struct EncodedFrame;
class InputStream;

/// A decoded video frame.
///
/// **Borrowed for the duration of the handler and no longer.** The library frees
/// the pixels when the handler returns, so anything kept has to be copied — a
/// pointer stored here is a use-after-free that reproduces under load and not in
/// tests.
///
/// The handler runs **inline on the library's delivery thread**, deliberately.
/// Blocking in it is the backpressure: while it runs, the FFI keeps only the
/// newest frame and drops the ones in between. Handing frames to a queue of your
/// own trades a bounded drop for unbounded latency and memory.
struct VideoFrame {
  /// The track this arrived on. Every recvonly video track decodes into one
  /// callback, so on a session with several this is what tells them apart.
  std::string_view track_name;

  /// BGRA pixels: B, G, R, A per pixel, `width * height * 4` bytes.
  const std::uint8_t* bgra = nullptr;
  std::uint32_t width = 0;
  std::uint32_t height = 0;

  /// The sender's frame counter, or 0 when the frame carried no trailer.
  std::uint64_t frame_id = 0;

  /// The sender's capture time in microseconds, or 0 with no trailer. Read in the
  /// engine's clock (`reactor::time_micros()`), not the system's.
  std::uint64_t timestamp_us = 0;

  /// Whatever the sender tagged this frame with — bytes, not text, and between
  /// the sender and the model. Empty when the frame carried no trailer, and empty
  /// is the normal case for a model that does not tag. Borrowed like the pixels.
  Bytes user_data;

  /// `width * height * 4`, the readable length of `bgra`.
  std::size_t size_bytes() const noexcept { return static_cast<std::size_t>(width) * height * 4U; }

  /// Whether this frame carried a metadata trailer at all.
  bool has_metadata() const noexcept { return frame_id != 0 || timestamp_us != 0; }
};

/// A decoded audio frame: interleaved 16-bit PCM.
///
/// Borrowed and inline, exactly as `VideoFrame`. The audio queue is short and
/// keeps its backlog rather than dropping, because there the queue is the jitter
/// buffer and a hole in it is audible — so a slow handler here costs latency.
struct AudioFrame {
  std::string_view track_name;

  /// Interleaved samples: `num_samples` in total, across `channels`.
  const std::int16_t* samples = nullptr;
  std::uint32_t num_samples = 0;
  std::uint32_t sample_rate = 0;
  std::uint32_t channels = 0;

  /// Samples per channel — `num_samples / channels`, which is what a device wants.
  std::uint32_t frames() const noexcept { return channels == 0 ? 0 : num_samples / channels; }
};

/// A named media slot on the session.
///
/// A handle, not an owner: it holds the client weakly, so a track parked in a
/// capture thread cannot keep the session — and the native handle — alive for the
/// life of that thread.
class Track {
 public:
  /// The declared name. Never changes.
  const std::string& name() const noexcept { return name_; }

  /// `Video` or `Audio`, or nothing before the session has declared its tracks.
  std::optional<TrackKind> kind() const;

  /// `SendOnly` or `RecvOnly`, or nothing before the session has declared them.
  std::optional<TrackDirection> direction() const;

  /// The SDP media id, once the track has been received. Nothing until then.
  ///
  /// Read from the client rather than remembered here: it is reported as tracks
  /// arrive and is renegotiated on a reconnect.
  std::optional<std::string> mid() const;

  /// Whether this track is paused right now.
  ///
  /// Read from the session, not cached, so it stays right across a reconnect —
  /// recvonly tracks resume automatically once connected, and a `Track` holding a
  /// stale `true` would go on claiming otherwise.
  bool paused() const;

  /// Receive decoded video frames.
  ///
  /// Throws `InvalidStateError` on a sendonly track: the callback would never
  /// fire, and a handler that never runs is indistinguishable from a model that
  /// sends nothing. Throws if the handler type does not match `kind()`.
  ///
  /// The handler runs inline on the library's thread. See `VideoFrame`.
  Subscription on_frame(std::function<void(const VideoFrame&)> handler);

  /// Receive decoded audio frames on a track whose `kind()` is `Audio`.
  /// Refuses the wrong kind or direction, as the video overload does.
  Subscription on_frame(std::function<void(const AudioFrame&)> handler);

  // ── Sending ────────────────────────────────────────────────────────────────

  /// Whether this sendonly slot is activated.
  ///
  /// Kept by the SDK rather than read back, because the session does not record
  /// it: `publish` is a control request and `unpublish` a notification, and
  /// neither leaves anything to query. **It is cleared whenever the status leaves
  /// `Ready`** — a reconnect resumes recvonly tracks and nothing else, so a slot
  /// published before one is not published after it.
  bool published() const;

  /// Activate the send slot, so the model has something to receive on.
  ///
  /// Publishing is what puts a sender behind the slot: pushing before it drops the
  /// frame, and this SDK refuses rather than letting it. Throws on a recvonly
  /// track, and on a session that is not `Ready`.
  std::future<void> publish();

  /// Deactivate the send slot.
  ///
  /// Synchronous — there is no round trip, only a local state change and a
  /// fire-and-forget notification. Throws when the notification could not be made;
  /// the track then stays published, so a retry is possible.
  void unpublish();

  /// Bounds for one sender's bitrate, in bits per second. A field left unset
  /// keeps the WebRTC default for that bound.
  struct Bitrate {
    /// A floor for this sender.
    std::optional<std::int32_t> min_bps;
    /// A ceiling for this sender. This is the field that matters — see
    /// `set_bitrate`.
    std::optional<std::int32_t> max_bps;
  };

  /// Bound what this sender may spend.
  ///
  /// This is the ceiling that actually caps a video encoder, and it is easy to
  /// hit without knowing it exists: with nothing set, WebRTC derives a sender's
  /// maximum from the frame size alone, and that maximum is 2500 kbps for
  /// anything above 960x540. 720p, 1080p and 4K all cap at 2.5 Mbps.
  ///
  /// ```cpp
  /// reactor::Track::Bitrate cap;
  /// cap.max_bps = 8'000'000;
  /// camera.set_bitrate(cap).get();
  /// ```
  ///
  /// `Reactor::set_bitrate` is the other ceiling — the whole connection's
  /// budget. The two are conjunctive, so raising only one changes nothing.
  ///
  /// A ceiling is permission, not a target: the encoder still spends only what
  /// the congestion controller allocated and what the picture needs. What
  /// raising it buys is headroom for the moments that would otherwise clip.
  ///
  /// Throws on a recvonly track — the sender behind an incoming track is the far
  /// end's, and nothing here can bound it — and on a session that is not `Ready`.
  std::future<void> set_bitrate(Bitrate bounds);

  /// Stop this recvonly track. Throws InvalidStateError on sendonly tracks.
  /// Nothing is generated while paused, which on a video track
  /// is visible only as a frozen frame.
  std::future<void> pause();

  /// Start this recvonly track again. Throws InvalidStateError on sendonly tracks.
  std::future<void> resume();

  /// What a pushed frame carries besides its pixels.
  struct FrameOptions {
    /// Bytes the far end reads as this frame's metadata. Sent as-is — JSON,
    /// protobuf or anything else is between the caller and the model — and
    /// dropped silently by a peer that did not declare it reads them, so tagging
    /// is safe whatever the far end supports.
    Bytes user_data;

    /// The moment this frame was captured, read from `reactor::time_micros()`.
    ///
    /// Read it **once per unit of produced media** and give every track the same
    /// value: tracks are synchronised by sharing a capture time, not by reaching
    /// the encoder at the same moment. Left empty, the frame is stamped as it is
    /// pushed, so several tracks capturing one moment arrive microseconds apart.
    std::optional<std::int64_t> capture_time_us;
  };

  /// Push one BGRA frame into a track whose `kind()` is `Video`.
  ///
  /// `bgra` must hold exactly `width * height * 4` bytes — checked here, because
  /// the FFI reads what it is told to read and a wrong length is a read past the
  /// end of the caller's buffer.
  ///
  /// Throws `InvalidStateError` on a recvonly track, before `publish()`, or once
  /// the session has left `Ready`; `BadRequestError` on a buffer that does not
  /// match. Each of those reaches the FFI, finds nothing to do, and returns — so a
  /// caller pushing at 30fps would see a model receiving nothing and no reason
  /// why.
  void push_frame(Bytes bgra, std::uint32_t width, std::uint32_t height,
                  const FrameOptions& options = {});

  /// The same, for a frame laid out as `format`: `pixels` must hold exactly
  /// `width * height * 4` bytes for `PixelFormat::Bgra`, `* 3` for
  /// `PixelFormat::Rgb`, which is converted to BGRA before the push.
  void push_frame(Bytes pixels, PixelFormat format, std::uint32_t width, std::uint32_t height,
                  const FrameOptions& options = {});

  /// Push interleaved 16-bit PCM into a track whose `kind()` is `Audio`.
  /// Throws `InvalidStateError` if the track kind does not match, as above.
  ///
  /// Capture rates: 8000, 16000, 24000, 32000, 44100 or 48000 Hz; mono or stereo.
  /// WebRTC resamples locally. `pcm.size` must divide evenly by `channels`.
  /// Throws `BadRequestError` for unsupported rates or channel counts.
  /// Pace pushes at the capture rate. Partial 10 ms blocks are buffered and
  /// discarded on format change or disconnect. Local audio tracks share a device.
  void push_frame(Samples pcm, std::uint32_t sample_rate = 48'000, std::uint32_t channels = 1);

  /// Push one encoded video frame to the runtime, its bytes as they are.
  ///
  /// Stepped sessions only: like `push_frame` there, this sends the frame to the
  /// runtime at once, or buffers it for the next `Reactor::step()` (see there).
  /// `data` is one H.264 access unit, and `width` and `height` the frame it
  /// decodes to:
  ///
  /// ```cpp
  /// for (const auto& packet : window) {   // keyframe first, in decode order
  ///   camera.push_encoded_frame(reactor::Bytes{packet.data(), packet.size()}, 1280, 720);
  /// }
  /// const auto result = client.step().get();
  /// ```
  ///
  /// The runtime decodes a track's encoded frames as one stream, as they arrive,
  /// and the model reads RGB frames as if they had been pushed raw. So push them
  /// in decode order, starting at a keyframe. A pushed frame that does not decode
  /// raises an `input_decode_failed` error event naming the track, whose next
  /// frame must then be a keyframe; a step whose buffered frames do not decode
  /// fails with `StepRefusedError`. Encoded and raw
  /// pushes to one track keep their push order. `options` tags and stamps the
  /// decoded frame, as for `push_frame`. The bytes are copied before this returns.
  ///
  /// Throws `InvalidStateError` on a streamed client, an audio or recvonly track,
  /// before `publish()`, or once the session has left `Ready`; `BadRequestError`
  /// for empty `data`, a zero `width` or `height`, or a codec this build does not
  /// know.
  void push_encoded_frame(Bytes data, std::uint32_t width, std::uint32_t height,
                          const FrameOptions& options = {}, VideoCodec codec = VideoCodec::H264);

  /// The same, for a frame described as an `EncodedFrame`.
  void push_encoded_frame(const EncodedFrame& frame);

  /// Open a stream on this input track: a run of frames with a start and an
  /// end, sent on the data channel as fast as you have them. Sends nothing
  /// until the first `InputStream::write`. Experimental: may change in a minor
  /// release.
  ///
  /// ```cpp
  /// auto reply = client.track("agent_audio").open_stream();
  /// for (const auto& chunk : tts.synthesize(text)) {
  ///   reply.write(reactor::Samples{chunk.data(), chunk.size()}, 24'000);
  /// }
  /// reply.end();
  /// ```
  ///
  /// The model reads each frame tagged with the stream's id, then an end frame,
  /// and up to four streams can be open on a track at once. A stream needs no
  /// `publish()`: its first frames give the track to this client. It works in
  /// streamed and stepped sessions, and in a stepped session its frames keep
  /// their place among the steps sent around them. Declared in
  /// `<reactor/input_stream.hpp>`, which `<reactor/reactor.hpp>` includes.
  ///
  /// Throws `InvalidStateError` on a recvonly track, when the session is not
  /// `Ready`, or when the runtime takes no streams on the track, which needs
  /// reactor-runtime 3.13.0 or later.
  InputStream open_stream();

 private:
  friend class Reactor;
  friend class TrackList;
  friend class detail::ClientImpl;

  Track(std::weak_ptr<detail::ClientImpl> client, std::string name)
      : client_(std::move(client)), name_(std::move(name)) {}

  /// The client, or a thrown `InvalidStateError` when it is gone.
  std::shared_ptr<detail::ClientImpl> client(const char* action) const;

  std::weak_ptr<detail::ClientImpl> client_;
  std::string name_;
};

/// An encoded video frame for a step: one H.264 access unit, its bytes as they
/// are, and the size of the frame it decodes to.
///
/// Push it with `Track::push_encoded_frame`, or pass it in a step's media
/// (`Reactor::step(state, commands, media)`). The runtime decodes a track's
/// encoded frames as one stream, as they arrive, so give them in decode order,
/// starting at a keyframe:
///
///     reactor::StepMedia media;
///     for (const auto& packet : window) {
///       media["webcam"].push_back(
///           reactor::EncodedFrame{reactor::Bytes{packet.data(), packet.size()}, 1280, 720});
///     }
///     const auto result = client.step(nullptr, {}, media).get();
///
/// **Borrowed**, like `Bytes`: `data` and `user_data` must stay valid until the
/// call that pushes the frame returns. `step()` pushes its media before it
/// returns, so a buffer that outlives that call is enough.
struct EncodedFrame {
  /// One access unit, Annex B. Not empty.
  Bytes data{};
  /// The decoded frame's size in pixels. Neither may be 0.
  std::uint32_t width = 0;
  std::uint32_t height = 0;
  VideoCodec codec = VideoCodec::H264;
  /// Tags the decoded frame, as `Track::FrameOptions::user_data` does.
  Bytes user_data{};
  /// Stamps the decoded frame, as `Track::FrameOptions::capture_time_us` does.
  std::optional<std::int64_t> capture_time_us{};
};

/// The tracks a session declared, filterable.
///
/// For discovery — "what does this model have?" — and for the case where a caller
/// would rather not hardcode a name. Filters chain in either order:
///
///     auto out = reactor.tracks().with_direction(reactor::TrackDirection::RecvOnly);
///     auto only_video = out.with_kind(reactor::TrackKind::Video).one();
class TrackList {
 public:
  TrackList() = default;

  /// Only the tracks of this kind.
  TrackList with_kind(TrackKind kind) const;

  /// Only the tracks pointing this way.
  TrackList with_direction(TrackDirection direction) const;

  /// The one track in this list.
  ///
  /// Throws `NotFoundError` when the list is empty and `InvalidStateError` when it
  /// holds more than one — a filter that matched several and a caller that wanted
  /// one is a question with no answer, and picking the first would answer it
  /// wrongly and silently.
  Track one() const;

  bool empty() const noexcept { return tracks_.empty(); }
  std::size_t size() const noexcept { return tracks_.size(); }
  const Track& operator[](std::size_t index) const { return tracks_.at(index); }

  std::vector<Track>::const_iterator begin() const noexcept { return tracks_.begin(); }
  std::vector<Track>::const_iterator end() const noexcept { return tracks_.end(); }

 private:
  friend class Reactor;
  friend class detail::ClientImpl;

  explicit TrackList(std::vector<Track> tracks) : tracks_(std::move(tracks)) {}

  std::vector<Track> tracks_;
};

}  // namespace reactor
