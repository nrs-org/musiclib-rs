# Native playback architecture (proposal)

Status: proposal. Written from this repo's code and live probes of YouTube and
Niconico. The reference repositories (Lyra, PipeMusic, OuterTune, NewPipe and
PipePipe extractors, the Spotify SDKs, ...) were **not** read for this
document; claims taken from memory of them are marked *unverified*.

## What the code already gives us

- The server owns the session (`playback.rs`): queue, current track, position,
  volume, repeat. Clients are *devices*: they subscribe to
  `GET /api/playback/events` (SSE), send `POST /api/playback/command`, and the
  active device sends `POST /api/playback/report` (`playing`, `position_ms`,
  `ended`, `next`). `remote.js` is one such client.
- Provider abstractions, metadata and the Spotify Web API (library, devices)
  are server-side Rust. They stay as they are.

## Problem with the first native milestone

`player.js` in a WebView advances the queue (`reportEnded` -> server ->
snapshot -> next `load`). When Android or iOS suspends the WebView's JS (even
with a foreground service alive), nothing advances the queue and resolvers
can't run. Native audio alone does not fix that. **Playback ownership must
move out of the page.** (The JS resolvers in `js/resolvers/` are verified
working against live services, but a suspended page can't call them.)

## Design

```
 WebView UI  ──(view + commands)──►  server session  ◄──(SSE/command/report)──  Native service
   (any tab, desktop)                (queue authority)                           (active device)
                                                                                 ├ resolvers
                                                                                 ├ ExoPlayer / AVPlayer
                                                                                 └ Spotify App Remote
```

1. **The native service is an active device.** It speaks the existing
   playback protocol itself (SSE + command + report), keeps its own foreground
   notification and media session, and advances through the server's queue
   when a track ends. The WebView becomes a remote: it shows state and sends
   commands, exactly as a second browser tab does today. Desktop is unchanged.
2. **Lazy stream resolution in the service.** On each track the service asks
   the server for the sources (as `player.js` does), resolves one, and plays
   it. URLs are temporary: store `{url, headers, expires_at}`; re-resolve on
   expiry or on a 403/410 mid-playback and resume at the current position.
   Prefetch the next track's URL shortly before the end (gapless-ish).
3. **Resolvers.** The tested logic is in `js/resolvers/` (YouTube Innertube
   with the Android VR client, Niconico guest watch API -> access-rights HLS
   with cookies). It must run where the service runs, so it is ported out of
   the page: Kotlin in the service on Android, Swift on iOS, or one Rust
   crate (UniFFI) for both. Recommendation: port to Kotlin first (the code is
   ~150 lines), keep `resolvers/test.mjs` as the live regression check, and
   move to a shared Rust crate only when the iOS app is real. SoundCloud still
   needs a resolver (client_id + `/resolve` + transcodings; *unverified*, to
   be probed like the others). YouTube client constants rot: the
   Android VR client works today without a PO token, but yt-dlp marks every
   client as wanting one, so expect breakage and keep a fallback list.
4. **Engines.** Android: Media3 ExoPlayer (+ HLS module for Niconico) in a
   `MediaSessionService`, headers via a `DataSource.Factory`. iOS: `AVPlayer`
   with `AVAudioSession` (`playback`), `MPNowPlayingInfoCenter` and
   `MPRemoteCommandCenter`; AVPlayer takes request headers through
   `AVURLAsset` options (`AVURLAssetHTTPHeaderFieldsKey`, undocumented but
   widely used; *unverified* for this use).
5. **Spotify.** Web API stays server-side (metadata, library, devices).
   Playback on the phone is App Remote, behind a `SpotifyBackend` interface
   with an Android and an iOS implementation. It controls the Spotify app;
   there is no audio to own.

## Spotify <-> native transitions while backgrounded (unresolved)

The service must hand off between its own ExoPlayer and the Spotify app. The
hazards, none of them tested yet:

- *Android, implemented 2026-12-23, not yet measured on a phone:*
  `SpotifyController` holds the App Remote connection while a Spotify track is
  playing, paused or next (`hold`/`release`), which keeps the Spotify app from
  being killed during a long pause. When it dies anyway, the SDK reports it and
  `PlaybackDevice.spotifyLost` starts the track again at its position (or, when
  paused, on the next play). Some vendors (Xiaomi's Autostart) block one app
  from starting another in the background; Spotify needs that allowed there.
- Does App Remote keep its connection when our app is backgrounded? On iOS
  the SDK is documented to need the app active to connect and to drop
  shortly after backgrounding (*unverified*); on Android the connection
  should hold only while our process is alive (a foreground service helps).
  **This is an assumption to test, not to rely on.**
- If the connection drops, the Web API (`PUT /me/player/play` against the
  phone's Spotify device) can still start the next Spotify track from the
  server, with no App Remote. That is the fallback and probably the primary
  path on iOS.
- Spotify -> native: detect end of track from the Web API / App Remote state,
  then start ExoPlayer. Android may refuse to start audio from the
  background without a foreground service; the service qualifies.
- Native -> Spotify: start via App Remote or Web API; our player must pause
  and give up audio focus first, or the two overlap.
- While Spotify plays in its own app, our service has nothing playing, so
  Android may demote or kill it. Mitigation: a `SimpleBasePlayer` in the
  session that mirrors the Spotify state (play/pause/metadata) so the
  foreground notification stays honest.

## Device test plan (needs the phone; none run)

1. Foreground service + native stream: survives 15 minutes backgrounded and a
   screen lock; Bluetooth play/pause; call and navigation-voice interruptions
   (audio focus loss/gain).
2. Track change while backgrounded with the WebView suspended: the service
   advances the server queue by itself (this is the test that matters).
3. App Remote: connect, background the app, log connection state every 30 s
   for 10 minutes; then send play via App Remote and via Web API. Record
   which still works, on Android and on iOS.
4. Spotify <-> YouTube transition, both directions, screen off.
5. URL expiry: pause for longer than the URL lifetime, resume.

## Constraints

- Respect restrictions: no DRM circumvention; age-gated, private or
  region-locked items fail with a visible error rather than a workaround.
  Spotify audio is never extracted (only controlled through its app).
  YouTube's terms discourage third-party playback: this is for personal use
  of a private library.
- Licenses: musiclib-rs is [AGPL-3.0-or-later](../LICENSE), which GPLv3 section 13 allows combining
  with GPL-3.0 code, so adapting NewPipeExtractor and PipePipeExtractor
  (both GPL-3.0) is fine if their copyright notices and attribution are kept
  in the copied files and the combined work stays AGPL-3.0. The current
  resolvers are written from yt-dlp's request flow and are not copies. The
  Spotify SDKs have their own terms (the Android AAR is not on Maven; ship it
  per its licence), which are not GPL-compatible grants: link, don't vendor.

## Next steps

1. Decide: Kotlin port of the resolvers now, or a shared Rust crate.
2. Native service as a playback device (SSE client, report, queue advance).
3. Run device tests 1-2 before building any Spotify work.
