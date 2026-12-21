# musiclib-rs architecture

musiclib-rs is a pretty huge piles of microservices (some are not really "micro"
in any sense) which links to each other in a pretty silly way. Users should really
understand each component and how it links together in the bigger picture, so I
myself wrote some human docs here to help you with it. I would advise you reading
all of this humanslop to get how things work, then use your favorite agent to
tweak and troubleshoot things yourself. Of course, feel free to copy&paste this
to your favorite LLM agent if you are too lazy to read humanslop in this day and
age.

> **Disclaimer:** content in this docs is 100% human-written, though I still use AI to
> format stuff because I'm lazy.

## Why musiclib-rs?

Compared to [plst4](https://github.com/btmxh/plst4), musiclib-rs is a much more ambitious project. To summarize,
it aims to (listed in difficulty order):

- **Play music** (targeting web and mobile) given metadata (YouTube URL, Spotify URL,
  etc.) while trying to comply with each platform's ToS. This is basically what
  [plst4](https://github.com/btmxh/plst4) tried to solve.
- **Fetch complete metadata** for every **entries** (tracks, artists, releases,
  release groups) from various providers (YouTube, Spotify, Musicbrainz, Discogs).
- **Deduplicate entries** that correspond to the same "entry", either by linking
  entries (if they don't really map to the same entry) or just link their
  identity. Examples below:
  - A Youtube Music track to its corresponding Spotify track.
  - A song is linked to its own MV. Under musiclib-rs' semantics, MV are counted
    to have the same identity as the same song (unlike Musicbrainz).
  - A cover of a song is linked with `derived_from` to its original track.
- **Deduce a standard staff list and credits** for a work. This is partially done
  (fetching this information from the providers directly), but a proper solution
  is LLM-powered credit extraction from free text for songs with missing credits.

Aside from these four main points, musiclib-rs is also built to interface with
[nrs-next](https://github.com/nrs-org/nrs-next) using the store protocol. Most users would not need this, so the docs
will not discuss this in detail.

The four objectives above is listed in difficulty order (from easy to hard) and
also performance cost order (from cheap to costly). Here we will briefly explain
why:

- **Playing music** on web is generally ToS-compliant (official embed player APIs),
  but on mobile (Android for now), it sit on a legally gray area (InnerTube APIs).
  See [2-legal.md](2-legal.md) for details on this.
- **Fetching metadata** using official APIs is painfully slow for a
  zero-self-host setting, therefore we recommend setting up
  [Musicbrainz](https://github.com/nrs-org/lightweight-mb) and
  [Discogs](https://github.com/nrs-org/lightweight-discogs) self-hosting
  ([guide](../ai/own-copies.md)). This takes a sizable amount of storage. Spotify API
  access also require a developer account with Spotify Premium (though users without
  Spotify Premium would not really need Spotify data since they can't really play
  music without the subscription), while YouTube Data API is free. Both these two
  APIs are very fast and generous (musiclib-rs batches requests pretty
  aggressively).
- The **deduplication process**, as of the current implementation, relies on a
  mid-size neural network model ([learned-matcher](https://github.com/nrs-org/learned-matcher))
  that prefers a modern GPU (I myself use a Laptop RTX 3060, but CPU inference
  can work too). Optionally one can enable Jev for decisions the model itself is
  not confident on. Since Jev is pretty cheap, the free monthly $5 credits would
  probably be enough for your need. Or you can set up a local Jev-compatible
  inference server (since it is rumored that Jev is just Qwen3.5 with some
  decorations, but Qwen3.5 again require a pretty beefy GPU). The problem with
  the current model is its accuracy, as of right now, is pretty bad.
- **Credit deduction** currently has no unified standard credit roles mapping,
  and once the LLM-based extraction code is wired in, would probably cost a lot
  of API bills.

## 1. The playback layer

### Web playback

Web playback is very straightforward. YouTube, SoundCloud, Niconico all use
iframe embedded players, while Spotify relies on the official
[Web Playback SDK](https://developer.spotify.com/documentation/web-playback-sdk/tutorials/getting-started).
These are all legitimate playback solution and permitted by these platforms.

> **Note:** Spotify Web Playback SDK requires a Spotify Premium account.

YouTube playback have these four options to choose from ([`youtube.rs`](../../src/player/youtube.rs), [`youtube_history.rs`](../../src/bin/server/youtube_history.rs)):

- **Signed out, no history:** this is basically what privacy nerds should choose.
- **Signed in, no history:** this will let the YouTube embedded player use your
  YouTube cookie to play video on your behalf. Use this if you need to watch
  private videos or videos that are age-restricted (not yet tested). However,
  YouTube may still record telemetry (no history here just means musiclib-rs
  won't send anything to YouTube server by itself)
- **Signed out/in + history from the server:** the embedded player will be signed
  out/in (like the two options above), but the server will also send additional
  telemetry data to YouTube. This is for folks that want their recommendation
  algorithm to take into musiclib-rs playbacks.

Also signing in would have the benefit of not showing ads on Premium accounts,
but that is worthless for anyone with a functioning ad-blocker.

### Android playback

Android users can technically use the web app, but that basically pauses
everything after a couple tracks. Therefore, we have a different path for mobile
playback on Android devices ([`docs/native-app.md`](../../docs/native-app.md),
[`docs/native-architecture.md`](../../docs/native-architecture.md)). The logic could
technically work for iOS devices, but the problem here is that I don't have
$99/year to give to Apple so if you want to play your music on iOS devices, feel
free to make an iOS app or something.

Android playback uses a real native player (ExoPlayer) to play audio to bypass
the embedded player limitations. Of course, this means getting the audio through
non-ToS-compliant ways ([`Resolvers.kt`](../../android/app/src/main/kotlin/app/musiclib/Resolvers.kt)):

- For **YouTube**, we use InnerTube API, which a lot of adless YouTube clients had already done.
- **SoundCloud** and **Niconico** uses similar APIs which no one probably bans.
- **Spotify** playback still requires a Premium account and needs you to install
  the official Spotify app. musiclib-rs will wake that up using the
  [App Remote SDK](https://github.com/spotify/android-sdk), which needs some setting up with
  the developer account ([`SpotifyController.kt`](../../android/app/src/main/kotlin/app/musiclib/SpotifyController.kt)).

Currently telemetry reporting is done only on the PC server, so Android playback
still reports telemetry on PC but not the edge server.
There is also
support for [PWA](../../docs/hosted-pwa.md) but that will probably get scrapped (the
PWA is basically as bad as the browser web app and get sweeped after 2-3 songs of
background playback).

### Edge server

Android playback is only useful when your main PC is turned off, but then the
Android app needs data to play and recommend your music, so that's where an
**[edge server](../ai/edge-server.md)** ([design notes](../../docs/plan-edge-server.md))
comes into effect.

An edge server can be thought of as a simpler server than your ground-truth PC
server. It can be deployed on a free-tier GCP VPS (`e2-micro`), for basically no
cost, or a cheap throwaway home lab server. Its only objectives are:

- Serve metadata for playback and record listening history.
- Recommend tracks like the PC server.

Since the edge server needs [Spotify Soloist](https://developer.spotify.com/documentation/soloist)
anyway if you want it to recommend Spotify tracks, you should deploy Soloist on the edge server
instead of the PC ([`scripts/edge-soloist.sh`](../../scripts/edge-soloist.sh)). If the
edge server is deployed on a headless VPS, you can use some data-directory hack to
copy the credentials there (use your favorite LLM agent) instead of doing the
documented Spotify app linking procedure on that server
([setup notes](../../docs/radio.md#one-soloist-for-the-pc-and-the-edge)).

The VPS, as is right now, will try to avoid sending InnerTube-like requests to
YouTube (because that's how you get banned off GCP), so the current implementation
will use your Android phone as a proxy ([`docs/plan-yt-relay.md`](../../docs/plan-yt-relay.md),
[`scripts/edge-yt-relay.sh`](../../scripts/edge-yt-relay.sh)).

Future plan includes streaming audio from Soloist to your phone (technically like
a wireless speaker so ToS-compliant?). I would do this once my TV ARM box thingy
arrives home.

### Music recommendation

Since we are aware of the sophisticatedness of modern music recommendation and
the pointlessness of fighting against them, we embrace them to give us new music
(of course privacy nerds can turn that off, by not using those).
Note that YouTube recommendation is currently being fetched via
[`ytmusicapi`](https://github.com/sigma67/ytmusicapi), which is unofficial and
probably non-ToS-compliant, and Spotify recommendation utilizes their official
[Spotify Soloist](https://developer.spotify.com/documentation/soloist) app. See
[`docs/radio.md`](../../docs/radio.md) for details.

- First, there is a **shuffle-mix**, which is crappy (basically random). It can use
  NRS scores, but even that is crappy nonetheless. It does have a lot of tweaks if
  you want to tweak how crappy your recommendation is, though. This should be
  mainly used as a music discovery source.
- Then, YouTube has two recommendation sources, **YouTube mix** and **YouTube Music radio**.
  These are basically the playlists that are recommended to you when you play music,
  any YouTube user should be familiar with them now. You need to log in for these
  to really work well, which is by giving musiclib-rs your YouTube cookie (it can
  auto-detect your browsers so there's that).
- Spotify has a **Spotify radio** source, which is based on
  [Spotify Soloist](https://developer.spotify.com/documentation/soloist). This use
  is probably non-ToS-compliant but it is mostly undistinguishable from legit usage.
  And that ToS is just Spotify not wanting other AI companies to scrap their data,
  which we don't, so yeah. However, this does not work out-of-the-box, and you
  will need to babysit a Spotify Soloist service on your PC or somewhere else.
- Finally, you can combine these recommendation sources using the **blend profile** to
  get a combined recommendation from multiple sources. Of course, this breaks things
  like Spotify recommending you songs in a certain order because it chops and
  mixes stuff, but that's not really important IMO.

### Scrobbling & Discord Rich Presence

We support [Last.fm scrobbling](../../docs/lastfm.md) and Discord Rich Presence. The
edge server will need [Discord Social SDK](../../docs/discord-edge.md)
([docs](https://docs.discord.com/developers/discord-social-sdk/core-concepts/oauth2-scopes))
because Discord Rich Presence requires a running Discord GUI app. This is pretty
straightforward. Though Last.fm here is a "maintain a profile for your friends to
see"-kind of situation, as musiclib-rs already record everything in your listening
history to make a yearly wrapped or Last.fm-like dashboard. See `omecon`.

## 2. The fetching layer (AI-generated for now)

The fetching layer is basically a crawler that talks to whatever providers you
have configured (MusicBrainz, Discogs, Spotify, YouTube, SoundCloud, Niconico,
etc.) and dumps everything into one SQLite DB. Because some sites don't have a
usable API, it also leans on two small helper servers: `yt-dlp` (port `3000`,
for SoundCloud and Niconico) and [`ytmusicapi`](https://github.com/sigma67/ytmusicapi)
(port `9001`, for YouTube Music). Of course, both is non-ToS-compliant.

To keep up with new releases without you pasting URLs every week, you add artists
as **update roots** and pick a **fetch preset** ([following artists](../ai/following-artists.md)).
Presets exist because not every artist releases music the same way: a normal
label artist is mostly on MusicBrainz/Spotify/Discogs, a cover singer (utaite)
uploads everything to YouTube/Niconico, and a VTuber's YouTube channel is 90%
gaming streams that would completely trash your library if you crawled it
blindly (so the VTuber preset only reads music-looking playlists). There is also
an annoying rule that you should fetch as much as you can — half-fetched entries
missing their children tend to end up with wrong artists or worse
recommendations.

### Hard-identity, soft-identity and relations

Music metadata is messy, so musiclib-rs splits "are these the same thing?" into
three buckets ([concepts](../ai/concepts.md)):

- **Hard-identity (hard merging):** some sources explicitly link to each other
  (for example, MusicBrainz pointing straight to a Spotify track or YouTube
  video). When musiclib-rs imports them, it follows those links like a graph
  and shoves everything connected into a single `entry` in the database. It
  trusts this blindly, which is great until a database has a bad link and
  glues two completely different songs together. Fixing it is a pain because
  the sources are already merged into one row — you have to press **Unmerge…**,
  cut the bad line, drop a **barrier** (so future imports don't glue them back
  together), and re-import those sources.
- **Soft-identity:** cross-links don't connect everything, so musiclib-rs also
  guesses using [`match.rhai`](../ai/configuration.md#5-matchrhai-optional)
  ([learned-matcher](https://github.com/nrs-org/learned-matcher)). Unlike hard
  merging, the entries stay separate rows in the DB and just get a
  `same_identity` link between them. The player treats them as one song, and if
  the model makes a dumb guess (it does), undoing it is cheap and painless on
  the **Graph** tab.
- **Relations:** things that *aren't* the same song — covers, remixes, live
  takes, instrumentals, TV-size cuts — stay separate entries connected by a
  relation edge (like `derived_from`). The player shows these as **editions**
  so you can pick which version you actually want to hear instead of silently
  playing a TV-size cut when you asked for the full song. Also reversible on the
  **Graph** tab.

### Self-hosting Musicbrainz

If you try to import anything serious straight off the public MusicBrainz API,
you will get rate-limited into oblivion. The proper solution is
[`musicbrainz-docker`](https://github.com/metabrainz/musicbrainz-docker), which
wants around 100 GB of disk even with search turned off. Since musiclib-rs only
reads a tiny slice of MusicBrainz anyway, we use
[`lightweight-mb`](https://github.com/nrs-org/lightweight-mb) instead — a Go
program that keeps just the parts musiclib-rs actually queries in a plain SQLite
WAL database ([setup guide](../ai/own-copies.md#musicbrainz)).

It takes about 20 GB at rest (30–40 GB while importing), which is a fifth of
the Docker setup and way less annoying to run. You bootstrap it once from three
[MusicBrainz dump](https://musicbrainz.org/doc/MusicBrainz_Database/Download)
tarballs (`mbdump.tar.bz2`, `mbdump-derived.tar.bz2`,
`mbdump-cover-art-archive.tar.bz2`), then replicate hourly updates using a
`METABRAINZ_ACCESS_TOKEN`. It doesn't update itself, and if MusicBrainz changes
its schema, replication stops until you rebuild it.

Separate from `lightweight-mb`, musiclib-rs also keeps its own **URL list**
(`mb_mirror.db`, ~3.3 GB, built with `musiclib-mb_extract_urls`). Before asking
MusicBrainz about a link during import, it checks this list first so it stops
wasting time asking about URLs MusicBrainz doesn't even have. One gotcha: the
URL list must never be newer than your MusicBrainz mirror, otherwise musiclib-rs
will keep asking for links your mirror hasn't replicated yet.

### Self-hosting Discogs

Same story as MusicBrainz: the public Discogs API rate-limits hard, so we run
[`lightweight-discogs`](https://github.com/nrs-org/lightweight-discogs)
([setup guide](../ai/own-copies.md#discogs)). It's another Go service that streams
Discogs' monthly CC0 XML dump (~11 GB compressed) straight from the internet
into a zstd-compressed SQLite file (~7 GB on disk) without saving the raw dump.
You still need a chunk of free disk for `--tmp-dir` while it imports, though.

Because Discogs only puts out dumps once a month, anything newer than the last
dump just falls back to the real `api.discogs.com` (`--upstream`). Re-running
sync pulls the new dump when one drops and hits `/_reload` on the running server
so you don't even have to restart it manually.

## 3. Soft-identity & relation inference (irrelevant)

## 4. Credits (WIP)
