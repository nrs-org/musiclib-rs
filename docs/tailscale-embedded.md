# Embedding Tailscale (tsnet) in the Android app

Status: research only, nothing built. Written 2026-12-16. Anything marked
**(unverified)** comes from secondary sources, inference, or could not be
confirmed against a primary source.

## Spike result (2026-12-16)

Built on `feat/tsnet-spike` (CI only: `.github/workflows/android-tsnet.yml`,
bridge in `android/tsnet-bridge/`), tailscale.com v1.106.6, Go 1.27.4,
gomobile arm64, tested on a Redmi Note 14 (Android 15), Wi-Fi.

- tsnet **works on Android as a normal app**: `import _
  "tailscale.com/feature/androidbin"` supplies the interface list, DNS and CA
  roots (this landed after the research; issue #17311 is still open but no
  longer blocks us). No `RegisterInterfaceGetter` code was needed.
- One bug of ours: tsnet panics without HOME/cache dir ("no safe place found to
  store log state"). Fixed by setting HOME and the XDG dirs to the state dir and
  `TS_NO_LOGS_NO_SUPPORT=true` (also stops log upload to Tailscale).
- Pass test with the Tailscale app's VPN off: `HttpURLConnection` to the
  `*.ts.net` server **directly fails** (`UnknownHostException`), **through the
  loopback CONNECT proxy returns HTTP 200** (TLS validated, 191-256 ms first
  request, 7-11 ms next).
- First sign-in: login-URL flow worked; the control connection was aborted three
  times (about 2 minutes) before it got through (Wi-Fi?), then `Running` in about 30 s.
- Cold restart (force-stop, relaunch): `Running` again in about 3 s, same
  tailnet IP, no new sign-in (state in `noBackupFilesDir`).
- Size: `libgojni.so` 22.2 MB (stripped, arm64 only); APK 5.7 MB -> 27.9 MB.
  Trimmed 2026-12-24: `ts_omit_*` tags for unused features (about 17.4 MB) and
  a compressed `.so` in the APK (about 6.2 MB) bring the release APK from
  26.7 MB to about 10.7 MB (local estimate, no cgo). Tailnet Lock is among the
  omitted features: add `tailnetlock` in `android.yml` if the tailnet enables it.

Not yet tested: ExoPlayer and WebView routed through the proxy, Doze/overnight
SSE, Wi-Fi to mobile handover, battery, the proxy credential. See the phase list
in the chat/PR.

## Question

Can `app.musiclib` reach the home server over Tailscale without the user
opening the Tailscale app first? Today the app uses plain HTTPS to a
`tailscale serve` hostname through the system VPN owned by the Tailscale app.

## Where the app touches the network (this repo)

- `MainActivity.kt`: WebView loads the hosted PWA (`APP_URL`,
  `https://musiclib-rs.btmxh.workers.dev/`, a public host). The PWA then calls
  the tailnet server from inside the WebView. The WebView also tells the
  service which server URL to use (`ACTION_CONFIGURE`).
- `PlaybackDevice.kt`: SSE (`/api/playback/events`) over `HttpURLConnection`
  with a 40 s read timeout (server pings every 15 s) plus other server calls;
  ExoPlayer `DefaultHttpDataSource` for audio.
- `Http.kt`: `HttpURLConnection` for the server and for public resolvers
  (YouTube, Niconico, SoundCloud) and the Spotify Web API.
- `PlaybackService.kt`: ExoPlayer with `DefaultHttpDataSource.Factory`.
- `app/build.gradle.kts`: minSdk 26, targetSdk 35, Media3 1.5.1,
  androidx.webkit 1.12.1, no OkHttp, no Cronet.

Consequence: only three client stacks need routing (WebView, `HttpURLConnection`
including ExoPlayer's data source). Only hosts under `*.ts.net` (and tailnet
`100.x` addresses) must go through the tailnet; YouTube, Spotify, the Workers
host etc. must stay direct.

## 1. What tsnet is and whether it runs on Android

- tsnet is a Go package embedding one Tailscale node in a process, on a
  userspace gVisor TCP/IP stack. No root, no tun device, and it needs no
  VpnService. Key API: `Server{Hostname, Dir, AuthKey, Ephemeral, ControlURL,
  Store, ClientSecret...}`, `Up`, `Dial`, `Listen*`, `LocalClient`, and
  `Loopback()` (a loopback SOCKS5 proxy plus LocalAPI, protected by generated
  credentials). `Dial` resolves tailnet names with the tailnet DNS first.
  - https://pkg.go.dev/tailscale.com/tsnet
  - https://tailscale.com/kb/1244/tsnet
- libtailscale (C library, `c-archive`/`c-shared`) wraps tsnet for other
  languages. Its README does not mention Android or iOS and gives no stability
  promise; bugs go to tailscale/tailscale. BSD-3-Clause.
  https://github.com/tailscale/libtailscale
- Tailscale's own Android app (tailscale-android) is built with Make, Gradle
  and `gomobile bind` and uses VpnService. BSD-3-Clause plus PATENTS.
  https://github.com/tailscale/tailscale-android . minSdk not stated on the
  page I could read **(unverified; check its `build.gradle`)**.
- Licensing: tailscale.com module is BSD-3-Clause, so embedding in a closed or
  open app is fine; keep the copyright notice (and Tailscale's PATENTS file
  terms).
- **tsnet on Android is not officially supported and has live upstream bugs:**
  - tailscale/tailscale#17311 (open): `tsnet.Server.Start` fails on Android
    with `netlinkrib: permission denied` because `net.Interfaces()` hits
    netlink, which SELinux denies for `untrusted_app` (reported on Android 16,
    still reproduced on v1.96.4 / Go 1.26.2 in Apr 2026). Brad Fitzpatrick said
    he wants it fixed (Oct 2025). Commits named "feature/androidbin: register
    Android cgo fallback" referencing it appeared in the tailscale repo in
    Dec 2026; whether a release contains them is **unverified**. Workarounds
    reported in the thread: a `netmon.InterfaceGetter` using `getifaddrs` via
    cgo (GlassOnTin's fork, works on a Pixel 8 Pro per the reporter, plus a
    peer-map wait after `Up()`), or a build-tag change for gomobile c-shared
    builds. https://github.com/tailscale/tailscale/issues/17311
  - Related: PR #19455 (opt-in getifaddrs getter, open), PR #15518 (stop using
    netlink on Android, merged Apr 2025), #9836 (tsnet start fails on Android,
    closed Apr 2025), #20983 (open: DNS queries to a tailnet-IP resolver
    intermittently dropped, ~5 s stalls, on Android; I did not confirm whether
    it affects tsnet or only the VPN app), #21719/#18245 (cert API and
    `ListenFunnel` TLS on Android; server-side features we do not use).
    https://github.com/tailscale/tailscale/issues?q=tsnet+android
- Build path: `gomobile bind -target android/arm64 -androidapi 26` produces an
  `.aar` with a `libgojni.so` (gomobile uses `-buildmode=c-shared`, cgo, NDK
  required; only strings, numbers, bytes, errors and simple structs/interfaces
  cross the boundary; panics across the boundary kill the process).
  https://pkg.go.dev/golang.org/x/mobile/cmd/gobind . The gomobile page showed
  no tagged or stable version marker, so treat it as a maintained-but-unversioned
  tool. Alternative: build `c-shared` yourself and call through JNI/JNA, which
  is more glue.
- Size: no official figure. tsnet_flutter documents about 20 MB for the Android
  arm64 shared library (about 22 MB x86_64) from a work-in-progress plugin
  (https://pub.dev/documentation/tsnet_flutter/0.3.0). A gomobile example
  (Outline, unrelated Go code) is about 4.5 MB, so the order of magnitude for
  tsnet is **likely 15-25 MB unstripped, less after `-ldflags "-s -w"` and
  shipping arm64-v8a only (unverified, measure it)**. Today's APK is small, so
  this would dominate it. ABI splits: ship `arm64-v8a` only (add `armeabi-v7a`
  only if an old 32-bit device matters; tailscale#10126 shows users asking for
  32-bit builds).
- minSdk 26 is not a problem for Go (Go's Android support floor is lower);
  `-androidapi 26` is the natural setting **(unverified against Go release
  notes)**.

## 2. Using an embedded node: userspace, no VpnService

Use tsnet purely in userspace. The app keeps the whole Android VPN slot free
(this also means it stops fighting other VPNs/ad blockers; see
https://github.com/tailscale/tailscale/issues/10126 for that exact demand).

The node is per-process networking, not a tunnel. Apps in the same process must
be told to use it. Everything runs in one process by default (MainActivity and
PlaybackService), which is what we want **(verify the manifest has no
`android:process`)**.

### Proxy design

Option A (recommended): a tiny local **HTTP CONNECT proxy written in Go** on
`127.0.0.1:<random port>`, backed by `srv.Dial(ctx, "tcp", host:port)`. Reasons:
- `HttpURLConnection`, ExoPlayer and WebView all support an HTTP proxy and send
  the *hostname* in CONNECT, so MagicDNS names resolve inside tsnet and no local
  DNS leak or failure occurs.
- ~50 lines of Go; no extra dependency.

Option B: tsnet's built-in `Loopback()` SOCKS5. Free, with credentials, but:
Chromium/WebView SOCKS5 does not do username/password auth **(unverified)** and
whether `java.net.Proxy(SOCKS)` on Android sends unresolved hostnames
**(unverified; test it)**. The `tailscale` userspace-mode docs recommend SOCKS5
as the general option and HTTP proxy for HTTP(S) only
(https://tailscale.com/kb/1112/userspace-networking).

Security gotcha: a loopback proxy is reachable by **every app on the phone**.
Mitigations: require `Proxy-Authorization` (random per-launch credential;
WebView answers 407 through `WebViewClient.onReceivedHttpAuthRequest`
**(unverified for proxy auth)**), restrict the proxy to a host allow-list
(only `*.ts.net` or the one server name), and use the ACL in section 3 so the
node itself can only reach the music server.

### Routing each client

| Client | How | Notes |
| --- | --- | --- |
| WebView | `androidx.webkit.ProxyController.setProxyOverride(ProxyConfig, executor, listener)` (check `WebViewFeature.PROXY_OVERRIDE`), call and wait for the listener **before** `loadUrl`. Rule `http://127.0.0.1:PORT` plus reverse bypass (`setReverseBypassEnabled`, added in webkit 1.5.0, app has 1.12.1) so only `*.ts.net` uses the proxy, or a bypass list. | https://developer.android.com/reference/androidx/webkit/ProxyController , https://developer.android.com/reference/androidx/webkit/ProxyConfig . Override is process-wide and replaces the system proxy for WebViews. Docs only name scheme filters http/https/all for *which requests* use a rule; that `socks5://` is accepted as a proxy URL is only shown by a community gist **(unverified)**, which is another reason for an HTTP proxy. Reverse-bypass pattern semantics need testing. |
| `HttpURLConnection` (`Http.kt`, `PlaybackDevice.kt`) | `URL.openConnection(Proxy(Type.HTTP, addr))` chosen per host: only `*.ts.net` gets the proxy; others `Proxy.NO_PROXY`. Put the choice in one helper next to `Http.request`. | Replace the direct `openConnection()` in `PlaybackDevice.kt:163` and `Http.kt:18`. |
| ExoPlayer | `DefaultHttpDataSource` uses `HttpURLConnection`, so use `ProxySelector.setDefault(custom)` (selects the proxy only for `*.ts.net`) or a custom `HttpDataSource.Factory`. No OkHttp/Cronet to migrate. | Default `ProxySelector` is process-wide; check it also applies to YouTube/SoundCloud streams (they should return `NO_PROXY`). |

### Gotchas

- **MagicDNS names**: only the tsnet node can resolve them (system resolver
  cannot). The hostname must reach tsnet, hence the HTTP CONNECT design. A name
  resolving through an unreachable system resolver would fail otherwise.
- **HTTPS certs from `tailscale serve`**: the server's cert is a normal public
  Let's Encrypt cert for the `*.ts.net` name. The client only does ordinary TLS
  validation inside the CONNECT tunnel, so the client needs no Tailscale cert
  API (the Android cert-API issues #18245/#21719 concern servers, not us).
  Needs the phone clock to be correct.
- **SSE**: a CONNECT tunnel is a plain TCP stream, so SSE works. Keep the
  existing 15 s server ping / 40 s read timeout; reconnect logic already exists
  (`runSse` backoff). Add a node-readiness gate so the first connect does not
  race `Up()` (GlassOnTin reports needing a peer-map wait after `Up()`).
- **Battery and Doze (inference, unverified)**: the node keeps a control
  connection, a DERP connection (or direct UDP) and WireGuard timers; it costs
  power like the Tailscale app does. Run it only while the foreground
  `PlaybackService` or the activity is alive and stop it when playback is idle
  and the UI is gone. The mediaPlayback foreground service already keeps the
  process alive. Expect a reconnect delay (seconds) on every cold start; show
  "connecting" in the UI and retry. Keep the state directory so reconnect does
  not re-login.
- **Network changes**: tsnet relies on netmon; on Android interface enumeration
  is the very thing that is broken (#17311), so re-test Wi-Fi to mobile
  handover, airplane mode toggles and sleep.
- **State dir**: holds the node private key. Put it in `noBackupFilesDir`
  (exclude from Auto Backup) as the tailscale Dart package advises
  (https://pub.dev/documentation/tailscale/0.3.0/).
- **Release hygiene**: no Go panics across gomobile (process exit); wrap exports
  in `recover`.

## 3. Authentication and the safest setup

Facts (primary sources):
- Auth keys: one-off, reusable, ephemeral, pre-approved, tagged; expiry 1-90 days
  (default 90). A device authorized by an expired key stays authorized until its
  node key expires (180 days by default). Tagged devices have node key expiry
  disabled by default. https://tailscale.com/kb/1085/auth-keys ,
  https://tailscale.com/kb/1028/key-expiry
- OAuth clients (`auth_keys` scope, tags required) mint auth keys via the API;
  access tokens last 1 hour; tsnet accepts `ClientSecret`/`TS_CLIENT_SECRET`
  and workload identity federation fields.
  https://tailscale.com/kb/1215/oauth-clients , tsnet page above
- Without an auth key tsnet prints a login URL on first start and, if device
  approval is on, an admin must approve the device.
  https://tailscale.com/kb/1244/tsnet

Choices:
1. **Interactive login URL** (no secret in the app). The node belongs to your
   user, gets that user's ACL identity, and its key expires in 180 days (need
   re-login via an in-app "Sign in" screen). Simple, but user-identity ACLs are
   broad, and the app needs a UI to open the login URL (read it from
   `LocalClient().WatchIPNBus` `BrowseToURL`/status **(API names unverified)**).
2. **Pre-created one-off, tagged, pre-approved auth key per device**, pasted once
   by the user into the app's setup screen (or scanned from a QR). Short expiry
   (1 day). Node becomes `tag:musiclib-phone`, key expiry disabled, no user
   identity. After first registration the key is useless, so a leaked copy of
   the pasted key is harmless once consumed. **Safest practical setup.**
3. OAuth client secret inside the app: **do not**. It can mint keys with its
   tag scope and cannot be kept secret in an APK. Only acceptable server-side.
4. Reusable or ephemeral keys: avoid. Reusable is risky if stolen; ephemeral
   nodes are deleted when offline, which suits short-lived workloads, not a
   phone that goes offline constantly (it would re-register and change IP).

Recommended policy (sketch; adapt names):
- Tag the server (`tag:musiclib-server`) and one tag for phones
  (`tag:musiclib-phone`), tag owner = you.
- Grant `tag:musiclib-phone` -> `tag:musiclib-server:443` only. The embedded node
  then cannot reach the rest of the tailnet even if the key leaks or another
  app abuses the loopback proxy.
- One node per device (each tsnet `Dir` has its own identity; never copy the
  state dir between devices, never share one reusable key). Name them
  `musiclib-<device>` via `Hostname`. Remove nodes of lost phones in the admin
  console.
- Never put a real key in the repo, in `BuildConfig`, in CI or in logs.

## 4. Prior art and Tailscale's stance

- tsnet is designed for embedding in Go programs; Tailscale documents it as a
  supported library. Mobile embedding is not documented or officially supported;
  the Android blockers above are open upstream bugs. I found no statement that
  forbids embedding, and the code is BSD-3. (No Tailscale policy page on mobile
  embedding found: **unverified**.)
- tailscale-android: Tailscale's own app, VpnService-based, gomobile.
  https://github.com/tailscale/tailscale-android
- TailSocks (community, tsnet-based Android client without VpnService):
  listed at https://tailscale.com/community/community-projects/tailsocks
  (page returned HTTP 500 when fetched; description comes from a search snippet,
  **unverified**); the tailscaled F-Droid app
  (https://f-droid.org/en/packages/io.github.bropines.tailscaled/) runs the
  daemon in userspace mode with local SOCKS5/HTTP proxies. Issue #10126 lists
  Asutorufa's tailscaled-socks5-android, bropines' fork and yuhaiin (embeds
  tsnet) as workarounds. I did not audit any of their maintenance status.
- Flutter packages: `tailscale` (pub.dev, claims Android userspace tsnet
  validated with a smoke app, pre-1.0, breaking changes expected, needs
  Go 1.26+ and the NDK) and `tsnet_flutter` (Android listed as local-only WIP,
  tunnel blocked by `net.Interfaces()`; this is the same #17311 problem).
  https://pub.dev/documentation/tailscale/0.3.0/ ,
  https://pub.dev/documentation/tsnet_flutter/0.3.0
- Unrelated hit: a fork `github.com/metacubex/tailscale/tsnet` exists
  (unverified purpose).

Takeaway: it works in the field, but only through patched or workaround code,
and upstream has not closed the gap as of my sources.

## 5. Alternatives

- **Stay with the Tailscale app, make it less manual (zero code).** Android
  "Always-on VPN" for Tailscale starts it at boot and restarts it; also disable
  battery optimisation for it. This fixes "must open Tailscale first" in most
  cases. (Android feature; I did not re-verify the exact Settings wording.)
- **Tailscale Funnel**: public URL for a tailnet service on ports 443/8443/10000,
  TLS only, beta, non-configurable bandwidth limits, anyone with the URL can
  reach it. Our player has **no login** (see `docs/plan-edge-server.md`:
  "The player has no login; never bind it to a public address"), so Funnel
  needs an auth layer first and is a poor fit for audio streaming because of
  the bandwidth limits. https://tailscale.com/kb/1223/funnel
- **Public reverse proxy with auth on the VPS edge server** (Caddy or nginx with
  TLS, plus real authentication: mTLS client cert, or a long random bearer token
  in a header/cookie checked by the proxy). No Tailscale on the phone at all,
  works from any network, no 20 MB native library, and the app already uses
  HTTPS. Costs: the edge server becomes an internet-facing service (needs
  rate limiting and the `docs/plan-edge-server.md` threat model revisited),
  token handling in the PWA/WebView/ExoPlayer, and VPS bandwidth. It reuses the
  edge deployment you already run.
- **WireGuard directly**: VpnService again (same VPN slot problem, plus Android
  background restrictions) or a userspace wireguard-go in-app (same size/proxy
  work as tsnet, but you lose MagicDNS, ACLs, NAT traversal and key
  management). Not better than tsnet.

## Recommendation

1. **Now, free**: turn on Always-on VPN for the Tailscale app. Re-evaluate
   whether the friction is solved.
2. **If still wanted: a spike on tsnet userspace, behind a feature flag**, on
   one arm64 build only. Treat it as a prototype, not a commitment, because
   Android support is an open upstream bug.
3. **If the prototype is flaky or too large, or the VPS edge is the real
   long-term path: auth-protected reverse proxy on the edge**, which also makes
   the app independent of Tailscale entirely.

### Step list for the tsnet spike (rough size/effort/risk)

1. Create `android/tsnet-bridge/` Go module: depends on `tailscale.com` at a
   pinned version, exports `Start(stateDir, hostname, authKey string) error`,
   `Status() string` (state, login URL), `ProxyAddr() string`, `Stop()`.
   Inside: `tsnet.Server{Dir, Hostname, AuthKey}`, `Up`, a CONNECT proxy
   goroutine on `127.0.0.1:0` with allow-list `*.ts.net` and a per-launch
   credential, `recover()` on every export. About 200-300 lines. Include the
   `getifaddrs` netmon workaround or a Tailscale version that contains
   upstream's `androidbin` fix (check #17311 status first).
2. Build with `gomobile bind -target android/arm64 -androidapi 26
   -ldflags "-s -w"` to an `.aar`; add a Nix devshell piece with the NDK and Go
   (the repo builds Android under Nix with a read-only SDK per
   `app/build.gradle.kts`; the NDK must be added to `flake.nix`).
   Measure the `.so` size and decide.
3. Gradle: add the `.aar` as a local dependency and restrict
   `ndk.abiFilters` to `arm64-v8a`.
4. Kotlin `Tailnet` singleton: starts the node, exposes the proxy address and a
   readiness future, stops it on service teardown. Start from
   `PlaybackService.onCreate` and `MainActivity.onCreate`, before any use.
5. Route traffic: `Http.kt` and `PlaybackDevice.kt` pick `Proxy` per host;
   install a default `ProxySelector` for ExoPlayer; in `MainActivity` call
   `ProxyController.setProxyOverride` (reverse bypass for `*.ts.net`) and
   only then `loadUrl`.
6. First-run UI: a setup screen for the one-off tagged auth key (or the login
   URL flow), state in `noBackupFilesDir`, "connecting / connected / failed"
   indicator.
7. Tailnet ACL: tags and the single grant from section 3.
8. Test matrix: cold start, Wi-Fi to cellular, Doze overnight (SSE reconnect),
   long SSE, background playback of a 1 h album, airplane mode, Android 13-16,
   revoked key, expired clock.

Estimate: 3-6 days for a working spike, 1-2 weeks to harden (UI, reconnect,
CI/Nix, Doze testing). APK growth likely 10-25 MB. Risk: **high-ish**, mostly
from upstream Android bugs (#17311, #20983), Go/NDK build maintenance on every
tailscale release, and battery behaviour. The reverse-proxy alternative is about
2-4 days of server work with a smaller blast radius in the app but a larger
security surface on the VPS.

## Open questions

- Has upstream shipped the `feature/androidbin` fix in a tagged release, and
  does it work in a gomobile `c-shared` build without a fork?
- Real arm64 `.so` size and cold-start-to-connected time on the user's phone.
- Does `ProxyController` accept `socks5://` and how does reverse bypass match
  `*.ts.net` (test on the device WebView version in use)?
- Does Android's `HttpURLConnection` send an unresolved hostname over SOCKS?
  (Moot if the HTTP CONNECT design is used.)
- Can WebView answer a 407 from the loopback proxy via
  `onReceivedHttpAuthRequest`? If not, the loopback proxy relies on the ACL and
  the allow-list alone.
- Battery cost over a day of idle with the foreground service.
- Is Always-on VPN enough, making the whole project unnecessary?
- Does the PWA's hosted origin (workers.dev) cause CORS or mixed-content
  trouble when API calls travel through the proxy? (It should be unchanged, but
  confirm.)
- Which edge-server auth scheme would the PWA support, if the proxy path wins?

## Sources

- https://pkg.go.dev/tailscale.com/tsnet
- https://tailscale.com/kb/1244/tsnet
- https://tailscale.com/kb/1112/userspace-networking
- https://tailscale.com/kb/1085/auth-keys
- https://tailscale.com/kb/1215/oauth-clients
- https://tailscale.com/kb/1028/key-expiry
- https://tailscale.com/kb/1223/funnel
- https://github.com/tailscale/libtailscale
- https://github.com/tailscale/tailscale-android
- https://github.com/tailscale/tailscale/issues/17311
- https://github.com/tailscale/tailscale/issues/10126
- https://github.com/tailscale/tailscale/issues?q=tsnet+android
- https://pkg.go.dev/golang.org/x/mobile/cmd/gobind
- https://developer.android.com/reference/androidx/webkit/ProxyController
- https://developer.android.com/reference/androidx/webkit/ProxyConfig
- https://pub.dev/documentation/tailscale/0.3.0/
- https://pub.dev/documentation/tsnet_flutter/0.3.0
- https://tailscale.com/community/community-projects/tailsocks
- https://f-droid.org/en/packages/io.github.bropines.tailscaled/
