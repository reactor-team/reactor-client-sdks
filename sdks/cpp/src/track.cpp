// `Track`, `TrackList`, and everything the client does on their behalf.
//
// The refusals are the point of this file. The native layer is permissive: a
// frame handler on a sendonly track simply never fires, and a track name the
// session never declared reaches the FFI, finds nothing, and returns. Either one
// looks exactly like a model that sends nothing, which is the most expensive
// thing to debug from the outside — so both throw here instead.

#include "reactor/track.hpp"

#include <algorithm>
#include <chrono>
#include <cstdint>
#include <functional>
#include <limits>
#include <memory>
#include <optional>
#include <string>
#include <utility>
#include <vector>

#include "detail/client_impl.hpp"
#include "detail/ffi.hpp"
#include "detail/log.hpp"
#include "detail/strings.hpp"
#include "reactor/errors.hpp"
#include "reactor/json.hpp"

namespace reactor {

// ── Spellings ────────────────────────────────────────────────────────────────

std::string_view to_string(TrackKind kind) noexcept {
  return kind == TrackKind::Audio ? "audio" : "video";
}

std::string_view to_string(TrackDirection direction) noexcept {
  return direction == TrackDirection::SendOnly ? "sendonly" : "recvonly";
}

std::string_view to_string(VideoCodec codec) noexcept {
  switch (codec) {
    case VideoCodec::H264:
      return "h264";
  }
  return "unknown";
}

std::optional<TrackKind> track_kind_from_string(std::string_view text) noexcept {
  if (text == "video") {
    return TrackKind::Video;
  }
  if (text == "audio") {
    return TrackKind::Audio;
  }
  // A kind this build does not know is not something to guess at: a track the SDK
  // cannot classify is one it must not claim to understand.
  return std::nullopt;
}

std::optional<TrackDirection> track_direction_from_string(std::string_view text) noexcept {
  if (text == "sendonly") {
    return TrackDirection::SendOnly;
  }
  if (text == "recvonly") {
    return TrackDirection::RecvOnly;
  }
  return std::nullopt;
}

namespace {

/// The declared names, as `"a", "b", "c"`, for an error message.
std::string quoted_list(const std::vector<std::string>& names) {
  if (names.empty()) {
    return "none — the session has not declared its tracks yet";
  }
  std::string text;
  for (std::size_t index = 0; index < names.size(); ++index) {
    if (index != 0) {
      text += ", ";
    }
    text += '"';
    text += names[index];
    text += '"';
  }
  return text;
}

}  // namespace

// ── Track ────────────────────────────────────────────────────────────────────

std::shared_ptr<detail::ClientImpl> Track::client(const char* action) const {
  auto client = client_.lock();
  if (!client) {
    throw InvalidStateError{std::string{"cannot "} + action + " on track \"" + name_ +
                            "\": the client it belongs to has been destroyed"};
  }
  return client;
}

std::optional<TrackKind> Track::kind() const {
  const auto declared = client("read the kind")->declared(name_);
  return declared ? std::optional<TrackKind>{declared->kind} : std::nullopt;
}

std::optional<TrackDirection> Track::direction() const {
  const auto declared = client("read the direction")->declared(name_);
  return declared ? std::optional<TrackDirection>{declared->direction} : std::nullopt;
}

std::optional<std::string> Track::mid() const { return client("read the mid")->track_mid(name_); }

bool Track::paused() const { return client("read the paused state")->track_paused(name_); }

Subscription Track::on_frame(std::function<void(const VideoFrame&)> handler) {
  return client("receive frames")->add_video_handler(name_, std::move(handler));
}

Subscription Track::on_frame(std::function<void(const AudioFrame&)> handler) {
  return client("receive audio")->add_audio_handler(name_, std::move(handler));
}

// ── Sending ──────────────────────────────────────────────────────────────────

bool Track::published() const { return client("read the published state")->is_published(name_); }

std::future<void> Track::publish() {
  auto op = std::make_unique<detail::PendingVoid>();
  op->operation = "publish_track";
  auto future = op->promise.get_future();
  client("publish")->begin_publish(std::move(op), name_);
  return future;
}

void Track::unpublish() { client("unpublish")->unpublish(name_); }

std::future<void> Track::pause() {
  auto op = std::make_unique<detail::PendingVoid>();
  op->operation = "pause_track";
  auto future = op->promise.get_future();
  client("pause")->begin_pause(std::move(op), name_);
  return future;
}

std::future<void> Track::resume() {
  auto op = std::make_unique<detail::PendingVoid>();
  op->operation = "resume_track";
  auto future = op->promise.get_future();
  client("resume")->begin_resume(std::move(op), name_);
  return future;
}

std::future<void> Track::set_bitrate(Bitrate bounds) {
  auto op = std::make_unique<detail::PendingVoid>();
  op->operation = "set_track_bitrate";
  auto future = op->promise.get_future();
  client("set the bitrate of")->begin_set_track_bitrate(std::move(op), name_, bounds);
  return future;
}

void Track::push_frame(Bytes bgra, std::uint32_t width, std::uint32_t height,
                       const FrameOptions& options) {
  client("push a frame")->push_video(name_, bgra, PixelFormat::Bgra, width, height, options);
}

void Track::push_frame(Bytes pixels, PixelFormat format, std::uint32_t width, std::uint32_t height,
                       const FrameOptions& options) {
  client("push a frame")->push_video(name_, pixels, format, width, height, options);
}

void Track::push_frame(Samples pcm, std::uint32_t sample_rate, std::uint32_t channels) {
  client("push audio")->push_audio(name_, pcm, sample_rate, channels);
}

void Track::push_encoded_frame(Bytes data, std::uint32_t width, std::uint32_t height,
                               const FrameOptions& options, VideoCodec codec) {
  push_encoded_frame(
      EncodedFrame{data, width, height, codec, options.user_data, options.capture_time_us});
}

void Track::push_encoded_frame(const EncodedFrame& frame) {
  client("push an encoded frame")->push_encoded_video(name_, frame);
}

InputStream Track::open_stream() { return client("open a stream")->open_stream(name_); }

// ── TrackList ────────────────────────────────────────────────────────────────

TrackList TrackList::with_kind(TrackKind kind) const {
  std::vector<Track> kept;
  for (const auto& track : tracks_) {
    if (track.kind() == kind) {
      kept.push_back(track);
    }
  }
  return TrackList{std::move(kept)};
}

TrackList TrackList::with_direction(TrackDirection direction) const {
  std::vector<Track> kept;
  for (const auto& track : tracks_) {
    if (track.direction() == direction) {
      kept.push_back(track);
    }
  }
  return TrackList{std::move(kept)};
}

Track TrackList::one() const {
  if (tracks_.empty()) {
    throw NotFoundError{"no track matched this filter"};
  }
  if (tracks_.size() != 1) {
    std::vector<std::string> names;
    names.reserve(tracks_.size());
    for (const auto& track : tracks_) {
      names.push_back(track.name());
    }
    // Picking the first would answer a question the caller did not ask, and do it
    // silently. Naming them lets them ask for the one they meant.
    throw InvalidStateError{"one() matched " + std::to_string(tracks_.size()) + " tracks: " +
                            quoted_list(names) + ". Narrow the filter, or ask for one by name."};
  }
  return tracks_.front();
}

namespace detail {

// ── What the session declared ────────────────────────────────────────────────

std::vector<ClientImpl::Declared> ClientImpl::declared_tracks() const {
  std::uint64_t generation = 0;
  {
    const std::lock_guard<std::mutex> lock(media_mutex_);
    if (declared_cache_) {
      return *declared_cache_;
    }
    generation = declared_generation_;
  }

  OwnedString json;
  {
    const std::lock_guard<std::mutex> lock(mutex_);
    json = OwnedString{ffi().tracks(handle_)};
  }
  if (!json.has_value()) {
    // Only a null handle answers null. Not cached: the next read is after a
    // connect, and that is exactly when the answer changes.
    return {};
  }

  const Json parsed = Json::parse(json.view(), nullptr, /*allow_exceptions=*/false);
  if (!parsed.is_array()) {
    log_warn_once("tracks-unparseable",
                  "the session's declared tracks could not be read; treating the session as "
                  "having declared none");
    return {};
  }

  std::vector<Declared> declared;
  declared.reserve(parsed.size());
  for (const auto& entry : parsed) {
    if (!entry.is_object()) {
      continue;
    }
    const auto name = entry.value("name", std::string{});
    const auto kind = track_kind_from_string(entry.value("kind", std::string{}));
    const auto direction = track_direction_from_string(entry.value("direction", std::string{}));
    if (name.empty() || !kind || !direction) {
      // A track this build cannot classify is left out rather than guessed at. It
      // will still be visible as a name the caller can be told about.
      log_warn_once("track-unclassified-" + name,
                    "the session declared track \"" + name +
                        "\" with a kind or direction this SDK does not recognise; it will not "
                        "appear in tracks()");
      continue;
    }
    const bool already_seen =
        std::any_of(declared.begin(), declared.end(),
                    [&name](const Declared& seen) { return seen.name == name; });
    if (already_seen) {
      // Two tracks under one name is not something a session should declare, and
      // the first one wins — which is what collecting them by name used to do.
      log_warn_once("track-duplicate-" + name,
                    "the session declared more than one track called \"" + name +
                        "\"; only the first is visible");
      continue;
    }
    declared.push_back(Declared{name, *kind, *direction});
  }

  {
    const std::lock_guard<std::mutex> lock(media_mutex_);
    // Only if nothing invalidated the cache while this read was in flight. If
    // something did, this list is the older one and the caller still gets it —
    // answering the question that was asked — but it does not become the answer to
    // the next one.
    if (generation == declared_generation_) {
      declared_cache_ = declared;
    }
  }
  return declared;
}

namespace {

/// The declared track by that name, or null. Linear, over a list a session's worth
/// of tracks long.
const ClientImpl::Declared* find_declared(const std::vector<ClientImpl::Declared>& declared,
                                          const std::string& name) {
  const auto found =
      std::find_if(declared.begin(), declared.end(),
                   [&name](const ClientImpl::Declared& entry) { return entry.name == name; });
  return found == declared.end() ? nullptr : &*found;
}

/// The names, still in declaration order, for a message that lists them.
std::vector<std::string> names_of(const std::vector<ClientImpl::Declared>& declared) {
  std::vector<std::string> names;
  names.reserve(declared.size());
  for (const auto& entry : declared) {
    names.push_back(entry.name);
  }
  return names;
}

}  // namespace

std::vector<std::string> ClientImpl::declared_names() const { return names_of(declared_tracks()); }

std::optional<ClientImpl::Declared> ClientImpl::declared(const std::string& name) const {
  const auto tracks = declared_tracks();
  if (const Declared* found = find_declared(tracks, name)) {
    return *found;
  }
  return std::nullopt;
}

std::optional<std::string> ClientImpl::track_mid(const std::string& name) const {
  const std::lock_guard<std::mutex> lock(media_mutex_);
  const auto found = track_mids_.find(name);
  if (found == track_mids_.end()) {
    return std::nullopt;
  }
  return found->second;
}

bool ClientImpl::track_paused(const std::string& name) const {
  OwnedString json;
  {
    const std::lock_guard<std::mutex> lock(mutex_);
    json = OwnedString{ffi().paused_tracks(handle_)};
  }
  if (!json.has_value()) {
    return false;
  }
  const Json parsed = Json::parse(json.view(), nullptr, /*allow_exceptions=*/false);
  if (!parsed.is_array()) {
    return false;
  }
  return std::any_of(parsed.begin(), parsed.end(), [&name](const Json& entry) {
    return entry.is_string() && entry.get<std::string>() == name;
  });
}

TrackList ClientImpl::tracks() {
  std::vector<Track> tracks;
  // In declaration order, which is what makes tracks()[0] mean the same thing here
  // as in every other SDK.
  for (const auto& declared : declared_tracks()) {
    tracks.push_back(Track{weak_from_this(), declared.name});
  }
  return TrackList{std::move(tracks)};
}

Track ClientImpl::track(const std::string& name) {
  const auto tracks = declared_tracks();
  if (find_declared(tracks, name) != nullptr) {
    return Track{weak_from_this(), name};
  }

  if (tracks.empty()) {
    // Nothing declared yet, so there is nothing to contradict. A track asked for
    // this early is legitimate — the caller knows their model — and the refusals
    // that matter happen when a handler or a push is attempted.
    return Track{weak_from_this(), name};
  }

  throw NotFoundError{"this session declares no track called \"" + name + "\". It declares " +
                      quoted_list(names_of(tracks)) + "."};
}

// ── Registering for media ────────────────────────────────────────────────────

namespace {

/// Refuse a handler that could never fire.
///
/// The whole reason this function exists: the FFI would accept every one of these
/// and simply never call back, which is indistinguishable from a model that sends
/// nothing.
void require_receivable(const std::string& name, const std::optional<ClientImpl::Declared>& track,
                        TrackKind wanted, const std::vector<std::string>& declared_names) {
  if (!track) {
    if (declared_names.empty()) {
      throw InvalidStateError{
          "cannot receive on track \"" + name +
          "\" yet: the session has not declared its tracks. Register frame handlers "
          "after connect() resolves, when the model has said what it sends."};
    }
    throw NotFoundError{"this session declares no track called \"" + name + "\". It declares " +
                        quoted_list(declared_names) + "."};
  }

  if (track->direction != TrackDirection::RecvOnly) {
    throw InvalidStateError{"track \"" + name +
                            "\" is sendonly: this client sends on it, so no frame will ever "
                            "arrive. Use push_frame() to send, and drop the handler."};
  }

  if (track->kind != wanted) {
    throw InvalidStateError{
        "track \"" + name + "\" carries " + std::string{to_string(track->kind)} + ", not " +
        std::string{to_string(wanted)} + ". Use on_frame() with a handler taking const " +
        (track->kind == TrackKind::Audio ? "AudioFrame&" : "VideoFrame&") + " instead."};
  }
}

}  // namespace

Subscription ClientImpl::add_video_handler(const std::string& name,
                                           std::function<void(const VideoFrame&)> handler) {
  const auto tracks = declared_tracks();
  const Declared* found = find_declared(tracks, name);
  require_receivable(name, found == nullptr ? std::nullopt : std::optional<Declared>{*found},
                     TrackKind::Video, names_of(tracks));

  std::uint64_t id = 0;
  {
    const std::lock_guard<std::mutex> lock(media_mutex_);
    id = video_handlers_[name].add(std::move(handler));
  }
  // `name` is captured by copy, not reference: this outlives the call that
  // created it, so a reference into `add_video_handler`'s own parameter would
  // dangle. clang-tidy flags the copy as an exception that could, in principle,
  // escape a callable that must not throw — true of any std::string copy, and
  // std::length_error is the only way that ever actually happens, which a track
  // name never gets close to.
  // NOLINTNEXTLINE(bugprone-exception-escape)
  return Subscription{[weak = weak_from_this(), name, id] {
    if (const auto self = weak.lock()) {
      // Not held across remove(): remove() can now block waiting for an
      // in-flight invoke() to finish (see its own comment), and a video
      // callback that reaches back into this client for anything guarded by
      // media_mutex_ would deadlock against this lock still being held here.
      // Safe to look the list up and drop the lock first, same as
      // deliver_video's own comment: entries are only ever added, so the
      // object found here outlives the lookup.
      Handlers<const VideoFrame&>* handlers = nullptr;
      {
        const std::lock_guard<std::mutex> lock(self->media_mutex_);
        const auto entry = self->video_handlers_.find(name);
        if (entry != self->video_handlers_.end()) {
          handlers = &entry->second;
        }
      }
      if (handlers != nullptr) {
        handlers->remove(id);
      }
    }
  }};
}

Subscription ClientImpl::add_audio_handler(const std::string& name,
                                           std::function<void(const AudioFrame&)> handler) {
  const auto tracks = declared_tracks();
  const Declared* found = find_declared(tracks, name);
  require_receivable(name, found == nullptr ? std::nullopt : std::optional<Declared>{*found},
                     TrackKind::Audio, names_of(tracks));

  std::uint64_t id = 0;
  {
    const std::lock_guard<std::mutex> lock(media_mutex_);
    id = audio_handlers_[name].add(std::move(handler));
  }
  // See add_video_handler's own comment on the capture and the NOLINT.
  // NOLINTNEXTLINE(bugprone-exception-escape)
  return Subscription{[weak = weak_from_this(), name, id] {
    if (const auto self = weak.lock()) {
      // See add_video_handler's own comment: not held across remove(), for
      // the same reason.
      Handlers<const AudioFrame&>* handlers = nullptr;
      {
        const std::lock_guard<std::mutex> lock(self->media_mutex_);
        const auto entry = self->audio_handlers_.find(name);
        if (entry != self->audio_handlers_.end()) {
          handlers = &entry->second;
        }
      }
      if (handlers != nullptr) {
        handlers->remove(id);
      }
    }
  }};
}

// ── Delivering media ─────────────────────────────────────────────────────────

void ClientImpl::deliver_video(const std::string& name, const VideoFrame& frame) {
  Handlers<const VideoFrame&>* handlers = nullptr;
  {
    const std::lock_guard<std::mutex> lock(media_mutex_);
    const auto found = video_handlers_.find(name);
    if (found != video_handlers_.end()) {
      // Safe to hold past the lock: entries are only ever added, so the object it
      // points at outlives this call. Removing a *handler* happens inside it,
      // under its own lock.
      handlers = &found->second;
    }
  }
  if (handlers == nullptr) {
    warn_about_unhandled(name);
    return;
  }
  // The frame's delivery stage ends as it reaches the app's handlers.
  ffi().frame_delivered();
  // Inline, on the thread the library called on. That is the contract: while this
  // runs, the FFI keeps only the newest frame.
  handlers->invoke(frame);
}

void ClientImpl::deliver_audio(const std::string& name, const AudioFrame& frame) {
  Handlers<const AudioFrame&>* handlers = nullptr;
  {
    const std::lock_guard<std::mutex> lock(media_mutex_);
    const auto found = audio_handlers_.find(name);
    if (found != audio_handlers_.end()) {
      handlers = &found->second;
    }
  }
  if (handlers == nullptr) {
    warn_about_unhandled(name);
    return;
  }
  handlers->invoke(frame);
}

void ClientImpl::warn_about_unhandled(const std::string& name) {
  {
    // Checked before anything expensive: this runs per frame, and reading the
    // declared tracks costs a map lookup at best.
    const std::lock_guard<std::mutex> lock(media_mutex_);
    if (!warned_tracks_.insert(name).second) {
      return;
    }
  }

  if (name.empty()) {
    log_warn(
        "a frame arrived that could not be matched to any declared track (the transceiver "
        "was unresolved). It has been dropped.");
    return;
  }
  if (declared(name).has_value()) {
    // Silent on purpose. A declared track with no handler is not a mistake: a
    // client may legitimately not care about one of several outputs, and there is
    // always a gap between connect() resolving and a handler being registered.
    // Warning here put a line in the output of every correct program.
    return;
  }
  log_warn("frames are arriving on track \"" + name +
           "\", which this session did not declare. They are being dropped.");
}

// ── Sending ──────────────────────────────────────────────────────────────────

bool ClientImpl::is_published(const std::string& name) const {
  const std::lock_guard<std::mutex> lock(media_mutex_);
  return published_.count(name) != 0;
}

bool ClientImpl::is_publishing(const std::string& name) const {
  const std::lock_guard<std::mutex> lock(media_mutex_);
  return publishing_.count(name) != 0;
}

namespace {

/// Refuse a push onto a track with no sender behind it yet.
///
/// Two states, two messages: a publish that was never asked for says to publish,
/// and one still in flight says to wait for it. Answering both with "publish() it
/// first" sends a caller who just did that round the loop again.
void require_published_state(const std::string& name, bool published, bool publishing) {
  if (published) {
    return;
  }
  if (publishing) {
    throw InvalidStateError{"track \"" + name +
                            "\" is still being published: the request has not been answered yet, "
                            "so there is no sender behind it. Wait for the publish() future "
                            "before pushing."};
  }
  throw InvalidStateError{"track \"" + name +
                          "\" is not published: publish() it first, or the frame is dropped "
                          "with nothing to send it."};
}

}  // namespace

void ClientImpl::require_published(const std::string& name) const {
  bool published = false;
  bool publishing = false;
  {
    const std::lock_guard<std::mutex> lock(media_mutex_);
    published = published_.count(name) != 0;
    publishing = publishing_.count(name) != 0;
  }
  require_published_state(name, published, publishing);
}

void ClientImpl::invalidate_declared() {
  const std::lock_guard<std::mutex> lock(media_mutex_);
  declared_cache_.reset();
  ++declared_generation_;
}

void ClientImpl::clear_published() {
  const std::lock_guard<std::mutex> lock(media_mutex_);
  published_.clear();
  // A publish still in flight when the session left ready is not going to put a
  // sender behind anything either.
  publishing_.clear();
}

ReactorHandle* ClientImpl::require_ready_handle(const char* action,
                                                const std::string& track_name) const {
  ReactorHandle* handle = nullptr;
  {
    const std::lock_guard<std::mutex> lock(mutex_);
    handle = handle_;
  }
  if (handle == nullptr) {
    throw InvalidStateError{std::string{"cannot "} + action + " track \"" + track_name +
                            "\": this client has not connected yet"};
  }
  const StaticString status{ffi().status(handle)};
  if (status_from_string(status.view()) != Status::Ready) {
    throw InvalidStateError{std::string{"cannot "} + action + " track \"" + track_name +
                            "\": the session is " + std::string{status.view()} +
                            ", not ready. Wait for connect() to resolve, or reconnect()."};
  }
  return handle;
}

ReactorHandle* ClientImpl::require_ready_session(const char* action) const {
  ReactorHandle* handle = nullptr;
  {
    const std::lock_guard<std::mutex> lock(mutex_);
    handle = handle_;
  }
  if (handle == nullptr) {
    throw InvalidStateError{std::string{"cannot "} + action +
                            ": this client has not connected yet"};
  }
  const StaticString status{ffi().status(handle)};
  if (status_from_string(status.view()) != Status::Ready) {
    throw InvalidStateError{std::string{"cannot "} + action + ": the session is " +
                            std::string{status.view()} +
                            ", not ready. Wait for connect() to resolve, or reconnect()."};
  }
  return handle;
}

namespace {

/// Refuse a send on a track that cannot send.
ClientImpl::Declared require_sendable(const std::string& name,
                                      const std::optional<ClientImpl::Declared>& track,
                                      const std::vector<std::string>& declared_names,
                                      const char* action) {
  if (!track) {
    if (declared_names.empty()) {
      throw InvalidStateError{std::string{"cannot "} + action + " track \"" + name +
                              "\" yet: the session has not declared its tracks."};
    }
    throw NotFoundError{"this session declares no track called \"" + name + "\". It declares " +
                        quoted_list(declared_names) + "."};
  }
  if (track->direction != TrackDirection::SendOnly) {
    // The FFI accepts this and does nothing with it, so a caller pushing at 30fps
    // sees a model receiving nothing and no reason why.
    throw InvalidStateError{"track \"" + name +
                            "\" is recvonly: the model sends on it and this client receives. "
                            "Use on_frame() to receive, not push_frame()."};
  }
  return *track;
}

}  // namespace

void ClientImpl::begin_publish(std::unique_ptr<Pending> op, const std::string& name) {
  try {
    const auto tracks = declared_tracks();
    const Declared* found = find_declared(tracks, name);
    require_sendable(name, found == nullptr ? std::nullopt : std::optional<Declared>{*found},
                     names_of(tracks), "publish");
    ReactorHandle* handle = require_ready_handle("publish", name);

    // In flight, not published: there is no sender behind the slot until the
    // request is answered, so a frame pushed in this window is refused with what to
    // wait for rather than taken and dropped.
    {
      const std::lock_guard<std::mutex> lock(media_mutex_);
      publishing_.insert(name);
    }

    auto* raw = track_pending(std::move(op));
    // See add_video_handler's own comment on capturing `name` by copy across a
    // completion boundary, and on the NOLINT.
    // NOLINTNEXTLINE(bugprone-exception-escape)
    raw->on_success = [weak = weak_from_this(), name] {
      if (const auto self = weak.lock()) {
        const std::lock_guard<std::mutex> lock(self->media_mutex_);
        self->publishing_.erase(name);
        self->published_.insert(name);
      }
    };
    // NOLINTNEXTLINE(bugprone-exception-escape)
    raw->on_failure = [weak = weak_from_this(), name] {
      if (const auto self = weak.lock()) {
        const std::lock_guard<std::mutex> lock(self->media_mutex_);
        self->publishing_.erase(name);
      }
    };
    ffi().publish_track(handle, name.c_str(), &completion_trampoline, raw);
  } catch (...) {
    op->fail(std::current_exception());
  }
}

void ClientImpl::unpublish(const std::string& name) {
  ReactorHandle* handle = nullptr;
  {
    const std::lock_guard<std::mutex> lock(mutex_);
    handle = handle_;
  }
  if (handle == nullptr) {
    // Nothing was ever published on a client with no handle, so there is nothing
    // to undo and nothing to complain about.
    return;
  }

  // The one sync call that reports failure by returning a heap error object.
  const OwnedString error{ffi().unpublish_track(handle, name.c_str())};
  if (error.has_value()) {
    // Left published on purpose: a failed unpublish that cleared the flag would be
    // unretryable, and the slot is still activated as far as the session knows.
    throw_error_payload(error.view(), "unpublish_track");
  }

  const std::lock_guard<std::mutex> lock(media_mutex_);
  published_.erase(name);
}

void ClientImpl::begin_pause(std::unique_ptr<Pending> op, const std::string& name) {
  try {
    const auto track = declared(name);
    if (!track) {
      const auto names = declared_names();
      if (!names.empty()) {
        throw NotFoundError{"no track named " + name + ". Declared: " + quoted_list(names)};
      }
      throw InvalidStateError{"cannot pause: the session has not declared its tracks yet"};
    }
    if (track->direction != TrackDirection::RecvOnly) {
      throw InvalidStateError{"cannot pause track " + name +
                              ": it is sendonly. Use unpublish() to stop sending."};
    }
    ReactorHandle* handle = require_ready_handle("pause", name);
    auto* raw = track_pending(std::move(op));
    ffi().pause_track(handle, name.c_str(), &completion_trampoline, raw);
  } catch (...) {
    op->fail(std::current_exception());
  }
}

void ClientImpl::begin_resume(std::unique_ptr<Pending> op, const std::string& name) {
  try {
    const auto track = declared(name);
    if (!track) {
      const auto names = declared_names();
      if (!names.empty()) {
        throw NotFoundError{"no track named " + name + ". Declared: " + quoted_list(names)};
      }
      throw InvalidStateError{"cannot resume: the session has not declared its tracks yet"};
    }
    if (track->direction != TrackDirection::RecvOnly) {
      throw InvalidStateError{"cannot resume track " + name +
                              ": it is sendonly. Use unpublish() to stop sending."};
    }
    ReactorHandle* handle = require_ready_handle("resume", name);
    auto* raw = track_pending(std::move(op));
    ffi().resume_track(handle, name.c_str(), &completion_trampoline, raw);
  } catch (...) {
    op->fail(std::current_exception());
  }
}

namespace {

/// Encode an optional bound for a C ABI that has no optional integer.
///
/// Unset becomes -1, the ABI's "leave this at the WebRTC default". Zero is
/// passed through rather than folded into unset: a caller who wrote 0 meant
/// something, and the engine's refusal says more than a silent reinterpretation
/// here would.
std::int32_t bitrate_bound(const std::optional<std::int32_t>& value) { return value.value_or(-1); }

}  // namespace

void ClientImpl::begin_set_bitrate(std::unique_ptr<Pending> op, const Reactor::Bitrate& bounds) {
  try {
    ReactorHandle* handle = require_ready_handle("set the bitrate of", model_);
    auto* raw = track_pending(std::move(op));
    ffi().set_bitrate(handle, bitrate_bound(bounds.min_bps), bitrate_bound(bounds.start_bps),
                      bitrate_bound(bounds.max_bps), &completion_trampoline, raw);
  } catch (...) {
    op->fail(std::current_exception());
  }
}

void ClientImpl::begin_set_track_bitrate(std::unique_ptr<Pending> op, const std::string& name,
                                         const Track::Bitrate& bounds) {
  try {
    // Undeclared, and recvonly, both refused here — a recvonly track's sender is
    // the far end's, so accepting would report success for an operation with
    // nowhere to land. Same guard `push_video` uses, for the same reason.
    const auto tracks = declared_tracks();
    const Declared* found = find_declared(tracks, name);
    require_sendable(name, found == nullptr ? std::nullopt : std::optional<Declared>{*found},
                     names_of(tracks), "set the bitrate of");

    ReactorHandle* handle = require_ready_handle("set the bitrate of", name);
    auto* raw = track_pending(std::move(op));
    ffi().set_track_bitrate(handle, name.c_str(), bitrate_bound(bounds.min_bps),
                            bitrate_bound(bounds.max_bps), &completion_trampoline, raw);
  } catch (...) {
    op->fail(std::current_exception());
  }
}

void ClientImpl::push_video(const std::string& name, Bytes pixels, PixelFormat format,
                            std::uint32_t width, std::uint32_t height,
                            const Track::FrameOptions& options) {
  prepare_video(name, pixels, format, width, height, options)();
}

std::function<void()> ClientImpl::prepare_video(const std::string& name, Bytes pixels,
                                                PixelFormat format, std::uint32_t width,
                                                std::uint32_t height,
                                                const Track::FrameOptions& options) {
  // The frame's submit stage starts here, so this SDK's own checks count.
  const auto started = std::chrono::steady_clock::now();
  const auto tracks = declared_tracks();
  const Declared* found = find_declared(tracks, name);
  const Declared declared_track =
      require_sendable(name, found == nullptr ? std::nullopt : std::optional<Declared>{*found},
                       names_of(tracks), "push a frame into");

  if (declared_track.kind != TrackKind::Video) {
    throw InvalidStateError{"track \"" + name +
                            "\" carries audio, not video. Use push_frame() with Samples for it."};
  }

  require_published(name);

  const bool rgb = format == PixelFormat::Rgb;
  const std::size_t pixel_count =
      static_cast<std::size_t>(width) * static_cast<std::size_t>(height);
  const std::size_t expected = pixel_count * (rgb ? 3U : 4U);
  if (pixels.data == nullptr || pixels.size != expected) {
    // The FFI reads what it is told to read, so a wrong length here is a read past
    // the end of the caller's own buffer.
    throw BadRequestError{"a " + std::to_string(width) + "x" + std::to_string(height) +
                          (rgb ? " RGB" : " BGRA") + " frame is " + std::to_string(expected) +
                          " bytes; this one is " + std::to_string(pixels.size) + "."};
  }

  ReactorHandle* handle = require_ready_handle("push a frame into", name);

  // The native library takes BGRA only, so RGB is converted here, the alpha the
  // wire format needs added opaque. The push owns the converted buffer.
  std::shared_ptr<const std::vector<std::uint8_t>> converted;
  const std::uint8_t* bgra = pixels.data;
  if (rgb) {
    auto buffer = std::make_shared<std::vector<std::uint8_t>>(pixel_count * 4U);
    for (std::size_t i = 0; i < pixel_count; ++i) {
      (*buffer)[i * 4U] = pixels.data[i * 3U + 2U];
      (*buffer)[i * 4U + 1U] = pixels.data[i * 3U + 1U];
      (*buffer)[i * 4U + 2U] = pixels.data[i * 3U];
      (*buffer)[i * 4U + 3U] = 0xFF;
    }
    bgra = buffer->data();
    converted = std::move(buffer);
  }
  const std::uint8_t* tag = options.user_data.empty() ? nullptr : options.user_data.data;
  const auto tag_len = static_cast<std::uint32_t>(options.user_data.size);
  const std::optional<std::int64_t> capture_time_us = options.capture_time_us;

  // `name` is copied, not borrowed, so the push owns all it holds but the frame's
  // own bytes; see add_video_handler's own comment on that copy and the NOLINT.
  // NOLINTNEXTLINE(bugprone-exception-escape)
  return [handle, name, bgra, converted, width, height, tag, tag_len, capture_time_us, started] {
    // The connection this frame belongs to; nothing between this and the push
    // below can block, so a reconnect has no time to land in between.
    const std::uint64_t generation = ffi().push_begin(handle);
    const std::chrono::duration<double, std::milli> binding_ms =
        std::chrono::steady_clock::now() - started;
    ffi().push_video_frame_timed(handle, name.c_str(), bgra, width, height, tag, tag_len,
                                 capture_time_us ? 1 : 0, capture_time_us.value_or(0),
                                 binding_ms.count(), generation);
  };
}

namespace {

/// The C ABI's `REACTOR_FRAME_ENCODING_*` for `codec`, or nothing for a value
/// this build does not know (only reachable by casting one into the enum).
std::optional<int> wire_encoding(VideoCodec codec) noexcept {
  switch (codec) {
    case VideoCodec::H264:
      return REACTOR_FRAME_ENCODING_H264;
  }
  return std::nullopt;
}

}  // namespace

void ClientImpl::push_encoded_video(const std::string& name, const EncodedFrame& frame) {
  prepare_encoded_video(name, frame)();
}

std::function<void()> ClientImpl::prepare_encoded_video(const std::string& name,
                                                        const EncodedFrame& frame) {
  const auto tracks = declared_tracks();
  const Declared* found = find_declared(tracks, name);
  const Declared declared_track =
      require_sendable(name, found == nullptr ? std::nullopt : std::optional<Declared>{*found},
                       names_of(tracks), "push an encoded frame into");

  if (declared_track.kind != TrackKind::Video) {
    throw InvalidStateError{"track \"" + name +
                            "\" carries audio; only a video track takes encoded frames."};
  }
  if (generation_ != Generation::Stepped) {
    // Encoded frames exist only as a step's input; a streamed session encodes
    // what it sends itself.
    throw InvalidStateError{
        "push_encoded_frame() needs a stepped session: create the client with "
        "Options::generation = reactor::Generation::Stepped"};
  }
  require_published(name);

  const auto encoding = wire_encoding(frame.codec);
  if (!encoding) {
    throw BadRequestError{"push_encoded_frame(): unknown codec " +
                          std::to_string(static_cast<int>(frame.codec)) + "; the one known is " +
                          std::string{to_string(VideoCodec::H264)}};
  }
  if (frame.data.data == nullptr || frame.data.empty()) {
    throw BadRequestError{"push_encoded_frame(): an encoded frame needs data"};
  }
  if (frame.width == 0 || frame.height == 0) {
    throw BadRequestError{"push_encoded_frame(): width and height are the decoded frame's, got " +
                          std::to_string(frame.width) + "x" + std::to_string(frame.height)};
  }
  if (frame.user_data.size > std::numeric_limits<std::uint32_t>::max()) {
    throw BadRequestError{"push_encoded_frame(): user_data is " +
                          std::to_string(frame.user_data.size) +
                          " bytes, more than a frame's tag can carry"};
  }

  ReactorHandle* handle = require_ready_handle("push an encoded frame into", name);
  const std::uint8_t* tag = frame.user_data.empty() ? nullptr : frame.user_data.data;
  const auto tag_len = static_cast<std::uint32_t>(frame.user_data.size);
  // See prepare_video on the copy of `name` and the NOLINT.
  // NOLINTNEXTLINE(bugprone-exception-escape)
  return [handle, name, encoding = *encoding, frame, tag, tag_len] {
    ffi().push_step_encoded_video_frame(
        handle, name.c_str(), encoding, frame.data.data, frame.data.size, frame.width, frame.height,
        tag, tag_len, frame.capture_time_us ? 1 : 0, frame.capture_time_us.value_or(0));
  };
}

void ClientImpl::push_audio(const std::string& name, Samples pcm, std::uint32_t sample_rate,
                            std::uint32_t channels) {
  prepare_audio(name, pcm, sample_rate, channels)();
}

std::function<void()> ClientImpl::prepare_audio(const std::string& name, Samples pcm,
                                                std::uint32_t sample_rate, std::uint32_t channels) {
  const auto tracks = declared_tracks();
  const Declared* found = find_declared(tracks, name);
  const Declared declared_track =
      require_sendable(name, found == nullptr ? std::nullopt : std::optional<Declared>{*found},
                       names_of(tracks), "push audio into");

  if (declared_track.kind != TrackKind::Audio) {
    throw InvalidStateError{
        "track \"" + name +
        "\" carries video, not audio. Use push_frame() with Bytes, width and height for it."};
  }
  require_published(name);
  const bool supported_rate = sample_rate == 8'000 || sample_rate == 16'000 ||
                              sample_rate == 24'000 || sample_rate == 32'000 ||
                              sample_rate == 44'100 || sample_rate == 48'000;
  if (!supported_rate || (channels != 1 && channels != 2)) {
    throw BadRequestError{
        "audio requires 8000, 16000, 24000, 32000, 44100 or 48000 Hz and 1 or 2 channels; got " +
        std::to_string(sample_rate) + " Hz and " + std::to_string(channels) + " channels."};
  }
  if (pcm.data == nullptr || pcm.size == 0 || pcm.size % channels != 0) {
    throw BadRequestError{
        "interleaved PCM must divide evenly by the channel count: " + std::to_string(pcm.size) +
        " samples across " + std::to_string(channels) + " channels."};
  }

  ReactorHandle* handle = require_ready_handle("push audio into", name);
  // See prepare_video on the copy of `name` and the NOLINT.
  // NOLINTNEXTLINE(bugprone-exception-escape)
  return [handle, name, pcm, sample_rate, channels] {
    ffi().push_audio_frame(handle, name.c_str(), pcm.data,
                           static_cast<std::uint32_t>(pcm.size / channels), sample_rate, channels);
  };
}

InputStream ClientImpl::open_stream(const std::string& name) {
  const auto tracks = declared_tracks();
  const Declared* found = find_declared(tracks, name);
  const Declared declared_track =
      require_sendable(name, found == nullptr ? std::nullopt : std::optional<Declared>{*found},
                       names_of(tracks), "open a stream on");
  // No require_published(): a stream's first frames give the track to this
  // client, without a sender behind the slot.
  ReactorHandle* handle = require_ready_handle("open a stream on", name);

  char* raw_error = nullptr;
  ReactorInputStream* stream = ffi().open_stream(handle, name.c_str(), &raw_error);
  const OwnedString error{raw_error};
  if (stream == nullptr) {
    throw_error_payload(error.view(), "open_stream");
  }
  // Owned from here, so a copy below that throws still frees it.
  std::unique_ptr<ReactorInputStream, decltype(ffi().input_stream_free)> owned{
      stream, ffi().input_stream_free};
  const char* raw_id = ffi().input_stream_id(stream);
  std::string id = raw_id == nullptr ? std::string{} : std::string{raw_id};
  std::string track_name = name;
  return InputStream{owned.release(), std::move(id), std::move(track_name), declared_track.kind};
}

}  // namespace detail
}  // namespace reactor
