// Private line protocol with the edge worker. Never log tokens or activity data.
#define DISCORDPP_IMPLEMENTATION
#include <discordpp.h>
#include <nlohmann/json.hpp>
#include <chrono>
#include <iostream>
#include <poll.h>
#include <thread>

using json = nlohmann::json;
using namespace std::chrono_literals;
namespace sdk = discordpp;

static sdk::Activity activity(const json &data) {
    sdk::Activity a;
    a.SetType(sdk::ActivityTypes::Listening);
    a.SetStatusDisplayType(sdk::StatusDisplayTypes::Details);
    a.SetDetails(data.at("details").get<std::string>());
    if (data.contains("state")) a.SetState(data["state"].get<std::string>());
    if (data.contains("details_url")) a.SetDetailsUrl(data["details_url"].get<std::string>());
    if (data.contains("timestamps")) {
        sdk::ActivityTimestamps times;
        const auto &t = data["timestamps"];
        times.SetStart(t.at("start").get<uint64_t>());
        if (t.contains("end")) times.SetEnd(t["end"].get<uint64_t>());
        a.SetTimestamps(times);
    }
    if (data.contains("assets")) {
        sdk::ActivityAssets assets;
        const auto &v = data["assets"];
        if (v.contains("large_image")) assets.SetLargeImage(v["large_image"].get<std::string>());
        if (v.contains("large_text")) assets.SetLargeText(v["large_text"].get<std::string>());
        if (v.contains("large_url")) assets.SetLargeUrl(v["large_url"].get<std::string>());
        if (v.contains("small_image")) assets.SetSmallImage(v["small_image"].get<std::string>());
        if (v.contains("small_text")) assets.SetSmallText(v["small_text"].get<std::string>());
        a.SetAssets(assets);
    }
    return a;
}

// One request at a time. The parent enforces deadlines and owns retries.
static int run(bool check) {
    std::optional<bool> result;
    sdk::Client client;
    if (check) {
        sdk::RunCallbacks();
        auto a = activity({{"details", "Test track"}, {"timestamps", {{"start", 123000}}}});
        return a.Type() == sdk::ActivityTypes::Listening ? 0 : 1;
    }
    std::string line;
    if (!std::getline(std::cin, line)) return 1;
    auto done = [&](sdk::ClientResult r) { result = r.Successful(); };
    auto wait = [&]() {
        while (!result.has_value()) {
            sdk::RunCallbacks();
            std::this_thread::sleep_for(20ms);
        }
        return result.value();
    };
    client.UpdateToken(sdk::AuthorizationTokenType::Bearer, std::move(line), done);
    if (!wait()) return 2;
    client.Connect();
    while (client.GetStatus() != sdk::Client::Status::Ready) {
        sdk::RunCallbacks();
        std::this_thread::sleep_for(20ms);
    }
    std::cout << "ready" << std::endl;
    pollfd input{0, POLLIN, 0};
    for (;;) {
        sdk::RunCallbacks();
        if (client.GetStatus() != sdk::Client::Status::Ready) return 3;
        int n = poll(&input, 1, 100);
        if (n == 0) continue;
        if (n < 0 || !std::getline(std::cin, line)) break;
        auto data = json::parse(line);
        if (data.is_null()) {
            client.ClearRichPresence();
            sdk::RunCallbacks();
        } else {
            result.reset();
            client.UpdateRichPresence(activity(data), done);
            if (!wait()) return 4;
        }
        std::cout << "ok" << std::endl;
    }
    client.Disconnect();
    return 0;
}

int main(int argc, char **argv) try {
    return run(argc == 2 && std::string(argv[1]) == "--check");
} catch (...) {
    return 1;
}
