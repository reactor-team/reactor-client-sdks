// 10 — Streams: a run of audio with a start and an end. Experimental.
//
// A stream sends one input track a run of frames on the data channel, as fast as
// you have them, with an explicit end: one reply of speech, say, that a
// talking-avatar model starts rendering before the whole reply has arrived. The
// model reads every frame tagged with the stream's id, then an end frame, so it
// never has to guess where a reply stops from silence.
//
// A stream needs no `publish()`. It needs reactor-runtime 3.13.0 or later, which
// takes streams on every input track; on an older runtime `open_stream()` throws.
//
//   export REACTOR_API_KEY=...
//   REACTOR_MODEL=owner/model ./10_stream
//
// Set REACTOR_INPUT_TRACK to the model's input audio track (default
// `agent_audio`). This sends two replies of a tone, each written in 100 ms pieces
// as fast as the SDK takes them.
//
// Docs: https://docs.reactor.inc/concepts/tracks

#include <algorithm>
#include <chrono>
#include <cmath>
#include <cstdint>
#include <cstdlib>
#include <iostream>
#include <optional>
#include <reactor/reactor.hpp>
#include <string>
#include <thread>
#include <vector>

namespace {

constexpr std::uint32_t RATE = 24'000;
constexpr std::size_t PIECE = RATE / 10;  // 100 ms of samples
constexpr double PI = 3.14159265358979323846;

std::optional<std::string> env(const char* name) {
  const char* value = std::getenv(name);
  if (value == nullptr || *value == '\0') {
    return std::nullopt;
  }
  return std::string{value};
}

/// Mono int16 PCM of a sine at `hz`.
std::vector<std::int16_t> tone(double hz, double seconds) {
  std::vector<std::int16_t> pcm(static_cast<std::size_t>(RATE * seconds));
  for (std::size_t i = 0; i < pcm.size(); ++i) {
    pcm[i] = static_cast<std::int16_t>(
        8000.0 * std::sin(2.0 * PI * hz * static_cast<double>(i) / static_cast<double>(RATE)));
  }
  return pcm;
}

}  // namespace

int main() {
  const auto model = env("REACTOR_MODEL");
  if (!model) {
    std::cerr << "set REACTOR_MODEL to a model with an input audio track, as owner/name\n";
    return 2;
  }
  const bool local = env("REACTOR_LOCAL") == std::optional<std::string>{"1"};
  const auto api_key = env("REACTOR_API_KEY");
  if (!api_key && !local) {
    std::cerr << "set REACTOR_API_KEY — https://www.reactor.inc/account/api-keys\n";
    return 2;
  }
  const std::string input_track = env("REACTOR_INPUT_TRACK").value_or("agent_audio");

  reactor::Options options;
  options.api_url = env("REACTOR_API_URL").value_or(std::string{reactor::DEFAULT_API_URL});
  options.local = local;
  reactor::Reactor client = api_key ? reactor::Reactor{*model, reactor::ApiKey{*api_key}, options}
                                    : reactor::Reactor{*model, options};

  // A refused stream arrives here as a StreamRefusedError naming it.
  auto errors = client.on_error(
      [](const reactor::ReactorError& error) { std::cerr << "error: " << error.what() << '\n'; });

  try {
    client.connect().get();
    std::cout << "session " << client.session_id().value_or("?") << " is ready\n";

    // docs:start stream-audio
    auto track = client.track(input_track);
    for (const double hz : {440.0, 660.0}) {
      auto reply = track.open_stream();
      const auto pcm = tone(hz, 2.0);
      for (std::size_t start = 0; start < pcm.size(); start += PIECE) {
        const std::size_t count = std::min(PIECE, pcm.size() - start);
        reply.write(reactor::Samples{pcm.data() + start, count}, RATE);
      }
      reply.end();  // the model reads its end frame
      std::cout << "sent " << reply.id() << ": 2 s at " << hz << " Hz\n";
    }
    // docs:end stream-audio

    std::this_thread::sleep_for(std::chrono::seconds{5});
    client.disconnect().get();
    return 0;
  } catch (const reactor::ReactorError& error) {
    std::cerr << "failed: " << error.what() << '\n';
    try {
      client.disconnect().get();
    } catch (const reactor::ReactorError&) {
    }
    return 1;
  }
}
