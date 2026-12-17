// `InputStream`: a stream on one input track, over the `reactor_input_stream_*`
// calls.
//
// The core checks a stream's format — rates, channel counts, an audio stream's
// first-write format, and a picture's size — and refuses with INVALID_STATE, so
// those are not repeated here. What is checked here is what C cannot carry: a
// length the library would otherwise read past, and a frame type that does not
// match the track, named in the message.

#include "reactor/input_stream.hpp"

#include <cstddef>
#include <cstdint>
#include <limits>
#include <string>
#include <string_view>
#include <utility>

#include "detail/ffi.hpp"
#include "detail/strings.hpp"
#include "reactor/errors.hpp"

namespace reactor {

namespace {

/// Throw the error object a stream call returned, freeing it; nothing on null.
void throw_if_error(char* raw, std::string_view operation) {
  const detail::OwnedString error{raw};
  if (error.has_value()) {
    throw_error_payload(error.view(), operation);
  }
}

}  // namespace

InputStream::InputStream(ReactorInputStream* stream, std::string id, std::string track_name,
                         TrackKind kind) noexcept
    : stream_(stream), id_(std::move(id)), track_name_(std::move(track_name)), kind_(kind) {}

InputStream::~InputStream() { release(); }

InputStream::InputStream(InputStream&& other) noexcept
    : stream_(std::exchange(other.stream_, nullptr)),
      id_(std::move(other.id_)),
      track_name_(std::move(other.track_name_)),
      kind_(other.kind_) {}

InputStream& InputStream::operator=(InputStream&& other) noexcept {
  if (this != &other) {
    release();
    stream_ = std::exchange(other.stream_, nullptr);
    id_ = std::move(other.id_);
    track_name_ = std::move(other.track_name_);
    kind_ = other.kind_;
  }
  return *this;
}

void InputStream::release() noexcept {
  if (stream_ != nullptr) {
    // Through the table rather than the symbol, so a test's fake sees the free
    // and can prove it happened exactly once.
    detail::ffi().input_stream_free(std::exchange(stream_, nullptr));
  }
}

ReactorInputStream* InputStream::require_open(const char* action) const {
  if (stream_ == nullptr) {
    throw InvalidStateError{std::string{"cannot "} + action +
                            " a stream that has been moved from: use the stream it was moved to"};
  }
  return stream_;
}

void InputStream::write(Samples pcm, std::uint32_t sample_rate, std::uint32_t channels) {
  ReactorInputStream* stream = require_open("write to");
  if (kind_ != TrackKind::Audio) {
    throw InvalidStateError{"stream \"" + id_ + "\" feeds track \"" + track_name_ +
                            "\", which carries video, not audio. Use write() with Bytes, width "
                            "and height for it."};
  }
  // A zero channel count reaches the core, which refuses every count outside
  // 1 to 8; dividing by it here would not.
  if ((pcm.data == nullptr && pcm.size != 0) || (channels != 0 && pcm.size % channels != 0)) {
    throw BadRequestError{
        "interleaved PCM must divide evenly by the channel count: " + std::to_string(pcm.size) +
        " samples across " + std::to_string(channels) + " channels."};
  }
  const std::size_t per_channel = channels == 0 ? 0 : pcm.size / channels;
  if (per_channel > std::numeric_limits<std::uint32_t>::max()) {
    throw BadRequestError{"a stream write takes at most " +
                          std::to_string(std::numeric_limits<std::uint32_t>::max()) +
                          " samples per channel; this one is " + std::to_string(per_channel) + "."};
  }
  throw_if_error(
      detail::ffi().input_stream_write_audio(
          stream, pcm.data, static_cast<std::uint32_t>(per_channel), sample_rate, channels),
      "write_audio");
}

void InputStream::write(Bytes bgra, std::uint32_t width, std::uint32_t height,
                        const FrameOptions& options) {
  ReactorInputStream* stream = require_open("write to");
  if (kind_ != TrackKind::Video) {
    throw InvalidStateError{"stream \"" + id_ + "\" feeds track \"" + track_name_ +
                            "\", which carries audio, not video. Use write() with Samples for it."};
  }
  const std::size_t expected =
      static_cast<std::size_t>(width) * static_cast<std::size_t>(height) * 4U;
  if (bgra.data == nullptr || bgra.size != expected) {
    // The library reads what it is told to read, so a wrong length here is a
    // read past the end of the caller's own buffer.
    throw BadRequestError{"a " + std::to_string(width) + "x" + std::to_string(height) +
                          " BGRA frame is " + std::to_string(expected) + " bytes; this one is " +
                          std::to_string(bgra.size) + "."};
  }
  throw_if_error(detail::ffi().input_stream_write_video(stream, bgra.data, bgra.size, width, height,
                                                        options.capture_time_us ? 1 : 0,
                                                        options.capture_time_us.value_or(0)),
                 "write_video");
}

void InputStream::end() {
  ReactorInputStream* stream = require_open("end");
  throw_if_error(detail::ffi().input_stream_end(stream), "end_stream");
}

}  // namespace reactor
