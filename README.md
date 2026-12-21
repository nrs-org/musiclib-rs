# musiclib-rs

A self-hosted music library and player. musiclib-rs imports music metadata
from MusicBrainz, Discogs, Spotify, YouTube and more, merges the duplicates,
keeps it current, and plays it back in a web player.

**Status**: *Experimental* experimental software. Expect to use an AI coding
agent to aid with troubleshooting. You are probably the second person to touch
this software anyway.

## Why

There are N video sharing platforms and M music streaming services.
Professionally licensed music is *mostly* on Spotify and similar services, but
everything else lands on YouTube or, sometimes, Niconico. Some songs are only
officially released on SoundCloud, and random osu! players reuploaded them to
YouTube.

[plst4](https://github.com/btmxh/plst4) was born as a media playback service
on top of these platforms' playback APIs, but it isn't designed for music
specifically, so it was little more than a web player. musiclib-rs fills the
gap: it stores and processes music metadata efficiently while keeping up with
upstream APIs.

## What you get

- **Import** an artist, release or track from any supported URL, with
  per-source fetch presets ([Following artists](guide/ai/following-artists.md)).
- **Deduplicate** the same recording across providers, with barriers you
  control.
- **Play** it in a web player with shuffle mixes, [radios](docs/radio.md) and
  [Last.fm scrobbling](docs/lastfm.md), also as a
  [hosted PWA](docs/hosted-pwa.md).
- **Stay current** with a scheduled library update
  ([Keeping it up to date](guide/ai/usage.md#keeping-it-up-to-date)).
- **Optionally connect to [NRS](guide/ai/usage.md#with-or-without-nrs)**, a separate scoring app.
  musiclib-rs doesn't need it.

## Guide

Start with the human-written docs:

1. [Architecture](guide/human/1-architecture.md): how the whole pile fits together (playback, edge, recommendations, fetching, mirrors).
2. [Legal, ToS & ban risks](guide/human/2-legal.md): what's compliant, what's gray, what's non-ToS, and what can actually get your account flagged.
3. [Setup & commands](guide/human/3-setup.md): copy-pasteable commands for PC, mirrors, VPS edge, hosted PWA, and Android.

### Older guides (AI-generated)

New here? There's also the [tutorial](guide/ai/tutorial.md): one artist imported
and playing, in about an hour.

The rest, in order:

1. [How it fits together](guide/ai/architecture.md): the pieces, and what each is for.
2. [The ideas behind musiclib](guide/ai/concepts.md): entries, sources, editions, and how duplicates are handled.
3. [Setting it up](guide/ai/configuration.md): keys, config files and presets.
4. [Using musiclib](guide/ai/usage.md): getting started, keeping it up to date,
   Last.fm, privacy, NRS, backups and troubleshooting.
5. [The player](guide/ai/player.md): playing, devices, queue, playlists.
6. [Following artists](guide/ai/following-artists.md): update roots and fetch presets.
7. [What plays next](guide/ai/recommendations.md): shuffle, radios and blends.
8. [Your own MusicBrainz and Discogs](guide/ai/own-copies.md): no more rate limits.
9. [Your own entries](guide/ai/local-entries.md): music that no website has.
10. [The edge server](guide/ai/edge-server.md): playing when your PC is off.
11. [The phone app and Discord](guide/ai/web-app-and-discord.md)

Design notes and plans (`docs/plan-*.md`), calibration data and agent
handoffs are in [`docs/`](docs/). They describe how things work and why;
they aren't a user manual.

## Contributing

Human-written docs are greatly appreciated, enhancements to the ML
learned-matcher and the softmatch process are also valuable to us.

See the [developer guide](docs/DEV.md) for building, testing and the
workflow. `CLAUDE.md` describes the architecture for coding agents and is a
useful overview for people too.

## License

musiclib-rs is licensed under the [GNU Affero General Public License,
version 3 or later](LICENSE) (`AGPL-3.0-or-later`).

Third-party assets and dependencies retain their own licenses.
