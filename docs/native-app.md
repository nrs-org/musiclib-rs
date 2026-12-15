# Native app shell

Android and iOS can't keep a browser tab's embedded players alive in the
background (Android kills the PWA after a few minutes). The native app is a
thin shell: a WebView hosts the player UI unchanged, and **native code owns
playback**, so the OS sees a real media app (Android: a `MediaSessionService`
foreground service; iOS: `AVAudioSession` with the `audio` background mode).

## Sharing code between platforms

Everything above the contract below is shared and lives in the web UI
(`src/bin/server/frontend/js/`). Each platform implements only the contract.
Keep platform code limited to:

- hosting the WebView and the bridge,
- the OS media session (notification / lock screen / remote commands),
- the audio engine for direct stream URLs (ExoPlayer / AVPlayer),
- source resolvers that can't be done in JS (see below).

Resolvers (YouTube Innertube, Niconico) are the part most worth sharing. The
plan is one Rust crate exposed to both platforms (UniFFI: Kotlin and Swift
bindings) rather than a Kotlin and a Swift copy. Spotify is per platform:
App Remote SDK exists for both and only controls the Spotify app.

## Bridge contract (JSON)

The shell's service is a playback *device* of the server's session
(docs/native-architecture.md): it follows the SSE feed, resolves and plays the
current track, reports back and lets the server advance the queue. The page
is a remote, and `player.js` never mounts an embed while `Native.available`.

The only page -> native message: `{cmd: "configure", serverUrl, deviceId}`,
through `window.MusiclibNative.send(json)` (Android) or
`webkit.messageHandlers.musiclib.postMessage(json)` (iOS), sent by
`js/native-device.js`. It also transfers the session to this device once per
page load (when nothing else was chosen).

## Status

Written, not built or run (no SDK yet): `android/` has the WebView, the
`PlaybackService` (ExoPlayer, media session, foreground) and `PlaybackDevice`
(SSE client, lazy resolution, expiry recovery, queue advance by `ended`
reports), with Kotlin resolvers for YouTube and Niconico ported from
`js/resolvers/` (verified live with `node js/resolvers/test.mjs`). Not done:
SoundCloud, Spotify (App Remote), iOS. A track with no native-playable source
is skipped, so Spotify-only tracks are skipped for now. Dependency versions
in `android/` are first guesses; bump them at the first build. Toolchain:
`nix develop .#android` (large, unfree SDK download).
