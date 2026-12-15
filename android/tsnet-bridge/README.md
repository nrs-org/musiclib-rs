# tsnet bridge (spike)

A Tailscale node (tsnet, userspace, no VpnService) plus a loopback HTTP
CONNECT proxy, bound for Kotlin with gomobile. Built by CI only
(`.github/workflows/android-tsnet.yml`): the module needs a newer Go than the
local Nix shell has, and the NDK. See `docs/tailscale-embedded.md`.

Local `gradle assembleDebug` works without the `.aar`: the app then compiles a
stub `TailnetBridge` (see `app/build.gradle.kts`).
