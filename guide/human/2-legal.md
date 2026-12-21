# ToS, licensing, and legal stuff (AI-generated, human-reviewed)

> **Disclaimer:** I am not a lawyer. This is just an honest list of what
> musiclib-rs does, which parts use official APIs, and which parts poke
> unofficial endpoints that are probably against someone's Terms of Service.
> Read it before you expose anything to the internet or put your main Google /
> Spotify account on the line.

The short version: **web playback is mostly ToS-compliant**, **metadata from
official APIs and CC0 dumps is fine**, and **Android native playback +
unofficial YouTube/Spotify radio tricks are gray-to-red**. None of this is DRM
circumvention or piracy/downloading — musiclib-rs never stores or proxies audio.

## At a glance

| Feature | Method | Status |
| --- | --- | --- |
| Web playback (YouTube, SoundCloud, Niconico) | Official iframe embeds | ✅ Compliant |
| Web playback (Spotify) | Official [Web Playback SDK](https://developer.spotify.com/documentation/web-playback-sdk/tutorials/getting-started) | ✅ Compliant *(Premium)* |
| Android Spotify playback | [App Remote SDK](https://github.com/spotify/android-sdk) + Web API | ✅ Compliant *(Premium)* |
| MusicBrainz / Discogs APIs & dumps | Official APIs, replication, CC0 dumps | ✅ Compliant |
| YouTube Data API v3 / Spotify Web API | Official APIs (within quota/rules) | ✅ Compliant |
| Last.fm scrobbling | Official [desktop auth & scrobble API](https://www.last.fm/api/scrobbling) | ✅ Compliant |
| Discord Rich Presence | Local IPC (PC) / [Social SDK](https://docs.discord.com/developers/discord-social-sdk/core-concepts/oauth2-scopes) (edge) | ✅ Compliant |
| Spotify radio ([Soloist](https://developer.spotify.com/documentation/soloist)) | Official binary, unintended use (queue harvesting) | ⚠️ Gray area |
| `yt-dlp` metadata helper | Scrapes SoundCloud / Niconico metadata | ⚠️ Gray / Non-ToS |
| Android YouTube playback | Innertube `/player` (`android_vr` / `ios_producer`) | ❌ Non-ToS |
| YouTube Music radio & YouTube Mix | [`ytmusicapi`](https://github.com/sigma67/ytmusicapi) (unofficial InnerTube) | ❌ Non-ToS |
| Server-side YouTube watch history | `ytmusicapi` `/history/*` pings | ❌ Non-ToS |
| Android SoundCloud / Niconico playback | Reverse-engineered public web/guest APIs | ❌ Non-ToS |

## Platform breakdown

### YouTube

- **Official / fine:**
  - Web iframe player (`youtube.com` when signed in, `youtube-nocookie.com` when
    signed out).
  - YouTube Data API v3 for metadata fetching (free, daily quota limits apply).
- **Not ToS-compliant:**
  - **Android native playback** ([`Resolvers.kt`](../../android/app/src/main/kotlin/app/musiclib/Resolvers.kt)):
    calls Innertube `/player` pretending to be `android_vr` (or `ios_producer`)
    to grab direct audio URLs for ExoPlayer. Same trick apps like NewPipe use.
    Breaks whenever YouTube rotates client constants or enforces PO tokens.
  - **YouTube Music radio & YouTube Mix** ([`ytmusicapi_server.py`](../../src/bin/ytmusicapi_server.py)):
    uses [`ytmusicapi`](https://github.com/sigma67/ytmusicapi), an unofficial
    InnerTube wrapper. If you sign in, it sends your own YouTube cookies.
  - **Server-side watch history** ([`youtube_history.rs`](../../src/bin/server/youtube_history.rs)):
    PC-only. Sends web-player-like watch/history pings via `ytmusicapi`. Note
    that running this alongside a signed-in embed on the same Premium account
    can actually stop the embed (YouTube thinks you're playing somewhere else).
  - **Phone relay on the edge** ([`plan-yt-relay.md`](../../docs/plan-yt-relay.md)):
    still the same unofficial `ytmusicapi` requests — it just routes them out
    through your Android phone's IP so a datacenter VPS (like GCP) doesn't get
    your account flagged. The relay is hard-restricted to `https://*.youtube.com`
    only (not an open proxy, and no audio passes through it).

### Spotify

- **Official / fine:**
  - Web Playback SDK in the browser (requires Spotify Premium).
  - Spotify Web API for metadata, library reads, and Connect control (requires
    a developer account with Premium for Dev Mode).
  - Android playback ([`SpotifyController.kt`](../../android/app/src/main/kotlin/app/musiclib/SpotifyController.kt)):
    uses the official App Remote SDK only to wake the Spotify app, then drives
    playback via the official Web API. Audio **never** leaves the Spotify app.
- **Gray area:**
  - **Spotify radio via [Soloist](https://developer.spotify.com/documentation/soloist)**
    ([`docs/radio.md`](../../docs/radio.md)): Soloist is Spotify's own headless
    Connect client, so the binary is legitimate. However, playing a
    `spotify:station:track:<id>`, immediately pausing, and reading the queue to
    work around Spotify closing the Recommendations API is almost certainly not
    what Spotify had in mind. It's indistinguishable from normal Connect usage,
    and it doesn't scrape or train AI models, so practical risk for personal use
    is low — still worth knowing. (Also, Soloist builds expire after 90 days.)
  - **Moving Soloist's data dir to a VPS:** technically just relocating your
    own paired session instead of re-pairing on a headless server.

### SoundCloud & Niconico

- **Official / fine:** web iframe embeds (SoundCloud Widget JS API, Niconico
  embed).
- **Not ToS-compliant:**
  - **Android SoundCloud resolver** scrapes a rotating `client_id` from
    SoundCloud's JS bundles and hits `api-v2.soundcloud.com/resolve` to get
    progressive MP3 / HLS streams.
  - **Android Niconico resolver** calls the guest `v3_guest` watch API and
    `access-rights/hls` endpoint with cookies to feed ExoPlayer.
  - **`yt-dlp` metadata helper** scrapes metadata for both sites (no audio
    downloads).

### MusicBrainz & Discogs

- **Public APIs:** fine as long as you obey their rate limits and User-Agent
  rules (musiclib-rs has a rate-limiting HTTP scheduler for this).
- **Self-hosted mirrors** ([`own-copies.md`](../ai/own-copies.md)):
  - **Discogs** monthly XML dumps are **CC0**.
  - **MusicBrainz** core data dumps are **CC0** (check the
    [MusicBrainz database license](https://musicbrainz.org/doc/MusicBrainz_Database)
    for supplementary/derived pieces). Replication updates require your own
    MetaBrainz access token.
  - `mb_mirror.db` (URL list) is built from the same MusicBrainz dump.

### Last.fm, Discord & optional AI

- **Last.fm** ([`docs/lastfm.md`](../../docs/lastfm.md)): official desktop auth and
  scrobble API. You supply your own API key and secret.
- **Discord** ([`docs/discord-edge.md`](../../docs/discord-edge.md)): official
  local IPC on the PC, official Social SDK (with PKCE OAuth) on the edge. Only
  shares tracks with known public visibility, and clears activity on pause.
- **Deduplication (`learned-matcher` & Jev):** local model inference stays on
  your machine; enabling optional Jev (`TYPESAFE_API_KEY`) sends entry metadata
  to TypeSafe's API.

## What musiclib-rs deliberately does *not* do

- **No DRM circumvention.** If a stream is DRM-protected, it isn't bypassed.
- **No Spotify audio extraction.** Spotify audio is only ever played by the
  official Web Playback SDK or the official Spotify app.
- **No bypassing access restrictions.** Region-locked SoundCloud tracks
  (`BLOCK` / `SNIP`), private videos, and age-gated items that refuse playback
  just fail with an error. (Signing into the official YouTube embed with your
  own cookie is the only exception — that's just using your own account.)
- **No downloading or proxying media.** Neither the PC server nor the edge
  server downloads, caches, or relays audio/video files.
- **No open proxy.** The Android YouTube relay only accepts `https` requests to
  `youtube.com` and its subdomains.

## Software licenses (not ToS)

- **musiclib-rs** is licensed under [**AGPL-3.0-or-later**](../../LICENSE).
- **Spotify App Remote SDK** (`spotify-app-remote-release-0.8.0.aar`) is
  proprietary and not GPL-compatible — it's fetched at CI build time, not
  committed to the repo.
- **Discord Social SDK** is proprietary — keep the ZIP and any
  `musiclib-edge-discord` build private, out of the repo and public registries.
- **External models and datasets** (like `learned-matcher` bundles on Hugging
  Face) keep their own licenses.

## What can actually get your account banned (or flagged)

Most "against ToS" stuff here gets ignored for a single person playing music.
What actually triggers bans or account flags is **looking like a bot / datacenter
scraper** or **giving away access**. Roughly from riskiest to safest:

| Action | Risk | Why / what actually happens |
| --- | --- | --- |
| **Sending signed-in YouTube requests from a VPS/datacenter IP** (GCP, AWS, etc.) | 🔴 **High** | Google aggressively flags cookie-authenticated InnerTube requests coming from datacenter IPs (challenges, forced sign-out, or account lock/ban). This is why the edge uses the [Android phone relay](../../docs/plan-yt-relay.md) instead of calling YouTube directly. |
| **Sharing / running a multi-user instance on one account** | 🔴 **High** | Multiple IPs/streams hitting one YouTube, Spotify, or Discord session looks like credential sharing or scraping. Also breaks playback anyway (Spotify only allows one active stream). |
| **Leaving `musiclib-edge` or PC server publicly exposed** | 🔴 **High** | There is no login. Anyone who finds it can hijack your playback, Spotify session, Last.fm scrobbling, Discord status, and cookies. |
| **Spamming YouTube watch-history pings alongside a signed-in embed** | 🟠 **Medium** *(annoying)* | Mostly breaks playback rather than banning (YouTube treats the pings as playing on another device and pauses the embed), though weird dual-session telemetry still looks unnatural. |
| **Heavy anonymous scraping of YouTube/SoundCloud/Niconico** | 🟠 **Medium** *(IP block)* | Usually gets your **IP** rate-limited or bot-checked ("Sign in to confirm you're not a bot"), not your account (unless you're sending cookies). `android_vr` / `ios_producer` clients can also rot or start demanding PO tokens. |
| **Using Spotify Soloist for station queue harvesting** | 🟡 **Low–Medium** | Indistinguishable from a normal Connect client for one person, *as long as* you aren't hammering hundreds of stations per minute. The real annoyance is that builds expire every 90 days and Spotify can revoke Dev Mode / keys if abused. |
| **Android native playback (YouTube InnerTube, SoundCloud, Niconico)** | 🟡 **Low** *(for your account)* | YouTube playback uses anonymous `android_vr` / `ios_producer` calls without your Google cookies, so the worst typical outcome is playback breaking or an IP challenge. SoundCloud/Niconico mostly just rotate IDs/tokens. |
| **Official APIs, embeds, CC0 dumps, Last.fm, Discord** | 🟢 **Basically none** | Stay inside rate limits (`http.yaml`) and don't leak your tokens/secrets. |

A few specific things that *actually* save you pain:

- **Never put your main Google account cookies on a VPS without the phone relay**
  — if you don't run the Android app, leave VPS YouTube radio signed out.
- **Don't run two Soloist instances with the same paired data dir** — two
  daemons sharing one device identity can fight or invalidate the session.
- **YouTube cookie rotation diverges** between PC and VPS — don't try to sync
  `youtube-cookies.txt` both ways; re-copy it fresh with
  [`edge-yt-relay.sh cookies`](../../scripts/edge-yt-relay.sh) when the VPS gets
  signed out.
- **Respect MusicBrainz / Discogs rate limits** on public APIs (or use the
  self-hosted mirrors) — hammering MB gets your IP/User-Agent blocked fast.
- **Discord Rich Presence:** only shares public tracks and clears on pause, so
  you don't accidentally broadcast private/unlisted YouTube URLs to your server.

## Practical risk notes

- **Personal self-hosted use vs. public service:** This project is built for
  private, personal use on your own machine/tailnet. Turning it into a public
  multi-user service (especially with InnerTube, `ytmusicapi`, or Soloist) is a
  completely different legal and ToS problem — don't do that.
- **Protect your accounts:** Use a throwaway/secondary account if you're
  worried about YouTube or Spotify flagging automated behavior, and avoid
  sending signed-in YouTube requests straight from a datacenter VPS IP.
- **Keep servers private:** Neither the PC server nor `musiclib-edge` has built-in
  authentication. Keep them on loopback or a private network like Tailscale.
