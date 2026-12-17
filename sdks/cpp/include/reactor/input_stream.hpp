// Streams: runs of frames to one input track, each with a start and an end.
//
// Experimental: may change in a minor release.
//
// A stream is sent on the data channel as fast as the client has its frames —
// one reply of speech, say, which a talking-avatar model renders as it arrives —
// and the model reads every frame tagged with the stream's id, then an end
// frame:
//
//     auto reply = client.track("agent_audio").open_stream();
//     for (const auto& chunk : tts.synthesize(text)) {   // int16 PCM, as generated
//       reply.write(reactor::Samples{chunk.data(), chunk.size()}, 24'000);
//     }
//     reply.end();
//
// The runtime takes streams on every input track of reactor-runtime 3.13.0 or
// later, in streamed and stepped sessions; in a stepped session a stream's
// frames keep their place among the steps sent around them.
#pragma once

#include <cstdint>
#include <optional>
#include <string>

#include "reactor/track.hpp"

// The native library's handle, declared and never defined here, so a consumer's
// translation units see a name and nothing of the C ABI behind it.
struct ReactorInputStream;

namespace reactor {

/// A stream on one input track. Obtain one from `Track::open_stream()`.
///
/// Experimental: may change in a minor release.
///
/// The first `write` starts the stream, and an audio stream's format — its
/// sample rate and channel count — holds for every later write. `end()` ends
/// it; so does the stream's connection closing, after which a write throws
/// `InvalidStateError`. A write that fails throws and sends nothing. Every call
/// is synchronous: a write hands its frames to the data channel before it
/// returns, and nothing is buffered.
///
/// When the runtime refuses the stream (a fifth stream open on the track, or a
/// track another client holds), `on_error` reports `StreamRefusedError` naming
/// the stream's `id()`, and every later `write` and `end` throws it.
///
/// Move-only. Destroying a stream releases it, ending it first, best effort,
/// when it sent frames and has not ended; the destructor never throws. A
/// moved-from stream throws `InvalidStateError` from `write` and `end`. Calls on
/// one stream from several threads are taken one at a time, but destroying or
/// moving it while another thread uses it is a data race, as for any object.
class InputStream {
 public:
  ~InputStream();

  InputStream(InputStream&& other) noexcept;
  InputStream& operator=(InputStream&& other) noexcept;

  InputStream(const InputStream&) = delete;
  InputStream& operator=(const InputStream&) = delete;

  /// The stream's id, as the model reads it in each frame's metadata and as a
  /// `StreamRefusedError` names it. Unique among one client's streams.
  const std::string& id() const noexcept { return id_; }

  /// The input track the stream feeds.
  const std::string& track_name() const noexcept { return track_name_; }

  /// What a written picture carries besides its pixels. A stream's frames
  /// carry its metadata and no tag of their own, so there is no `user_data`.
  struct FrameOptions {
    /// The moment this picture was captured, read from `reactor::time_micros()`.
    /// Left empty, the picture is unstamped.
    std::optional<std::int64_t> capture_time_us;
  };

  /// Send interleaved 16-bit PCM into a stream on an audio track, at once.
  ///
  /// From 8000 to 192000 Hz with 1 to 8 channels; the runtime mixes it to mono
  /// and resamples it to the track's rate. The first write sets the stream's
  /// rate and channels, and every later write must match them. A piece larger
  /// than one data-channel message is sent as several. `pcm.size` must divide
  /// evenly by `channels`.
  ///
  /// Throws `InvalidStateError` on a video track, for a format out of range or
  /// different from the first write's, for empty `pcm`, and for a stream that
  /// has ended or whose connection closed; `BadRequestError` for PCM that does
  /// not divide by `channels`; `StreamRefusedError` for a refused stream;
  /// `DisconnectedError` while the session is not ready.
  void write(Samples pcm, std::uint32_t sample_rate = 48'000, std::uint32_t channels = 1);

  /// Send one BGRA picture into a stream on a video track, at once.
  ///
  /// `bgra` must hold exactly `width * height * 4` bytes — checked here, because
  /// the native library reads what it is told to read. The model reads it as RGB
  /// with the stream's metadata. A picture is sent in one data-channel message
  /// and cannot be split.
  ///
  /// Throws `InvalidStateError` on an audio track, and for a stream that has
  /// ended or whose connection closed; `BadRequestError` for a buffer that does
  /// not match; `MessageTooLargeError` for a picture larger than one message;
  /// `StreamRefusedError` for a refused stream; `DisconnectedError` while the
  /// session is not ready.
  void write(Bytes bgra, std::uint32_t width, std::uint32_t height,
             const FrameOptions& options = {});

  /// End the stream: the model reads its end frame after its last one.
  ///
  /// A stream that sent nothing, or has ended, returns and sends nothing.
  /// Throws `StreamRefusedError` for a refused stream, and `DisconnectedError`
  /// while the session is not ready, leaving the stream open.
  void end();

 private:
  friend class detail::ClientImpl;

  InputStream(ReactorInputStream* stream, std::string id, std::string track_name,
              TrackKind kind) noexcept;

  /// The handle, or a thrown `InvalidStateError` for a moved-from stream.
  ReactorInputStream* require_open(const char* action) const;

  /// Free the handle, if this still holds one.
  void release() noexcept;

  ReactorInputStream* stream_ = nullptr;
  std::string id_;
  std::string track_name_;
  TrackKind kind_ = TrackKind::Audio;
};

}  // namespace reactor
