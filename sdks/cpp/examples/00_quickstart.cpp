// 00 — Quickstart: the program the docs quickstart shows, kept here so CI
// builds it against the SDK.
//
// FastH3-Omni starts idle. After connect() reaches ready, this enables
// autoplay and queues one eight-second clip, then prints the size of each
// decoded video frame as the clip streams. The audio on `main_audio` is not
// received.
//
//   export REACTOR_API_KEY=...
//   ./00_quickstart
//
// Docs: https://docs.reactor.inc/quickstart
//       https://docs.reactor.inc/model-api-reference/fast-h3-omni/overview

// docs:start quickstart
#include <cstdlib>
#include <iostream>
#include <reactor/reactor.hpp>

int main() {
  const char* api_key = std::getenv("REACTOR_API_KEY");
  if (api_key == nullptr) {
    std::cerr << "set REACTOR_API_KEY\n";
    return 1;
  }

  reactor::Reactor client{"reactor/fast-h3-omni", reactor::ApiKey{api_key}};

  try {
    client.connect().get();

    // Register once connect() resolves — earlier throws, since the session has
    // not declared its tracks yet.
    auto output = client.track("main_video");
    auto frames = output.on_frame([](const reactor::VideoFrame& frame) {
      std::cout << "Frame: " << frame.width << "x" << frame.height << '\n';
    });

    client.send_command("set_autoplay", {{"enabled", true}}).get();
    client
        .send_command("enqueue", {{"prompt",
                                   "A river winds through an alpine valley. The camera glides "
                                   "forward as water rushes and birds call."},
                                  {"seconds", 8}})
        .get();

    std::cout << "Waiting for the clip. Press Enter to disconnect.\n";
    std::cin.get();
    client.disconnect().get();
  } catch (const reactor::ReactorError& error) {
    std::cerr << "failed: " << error.what() << '\n';
    // Disconnect anyway: a client that goes away without disconnecting leaves
    // the session running.
    try {
      client.disconnect().get();
    } catch (const reactor::ReactorError&) {
    }
    return 1;
  }
}
// docs:end quickstart
