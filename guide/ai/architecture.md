# How it fits together

musiclib is a few small programs that talk to each other. You don't need all
of them, but it helps to know what each one is for.

## The server

`server` is the main program. It runs the web player and keeps your library in
one database file. Open `http://127.0.0.1:4600` in a browser and you're in the
player.

## Where the music info comes from

musiclib doesn't know any music by itself. It asks other sites. Most need a
key or a helper first. Only MusicBrainz works without one:

| Source | What you need |
| --- | --- |
| MusicBrainz | nothing (a token raises the limit) |
| Discogs | a user token |
| Spotify | a client ID and secret |
| YouTube | an API key |
| SoundCloud, Niconico | the yt-dlp helper |
| YouTube Music | the ytmusicapi helper |

You only need the ones you use. Skip a source and musiclib skips it too.

## The two helpers

Two small programs run next to the server so it can reach sites that have no
proper API:

- **yt-dlp helper** (port 3000), for SoundCloud and Niconico.
- **ytmusicapi helper** (port 9001), for YouTube Music.

## The tools

Besides the server, there are command line tools: `import` adds music from a
URL, `dedup` re-applies your Unmerge splits, and the `mb_*` tools build and
update [the URL list](#the-url-list). See
[Command line tools](usage.md#command-line-tools).

## Skipping the rate limits

MusicBrainz and Discogs both slow you down if you ask too much, and a big
import asks a lot. The fix is to run your own copy of each. Two small programs
do this, and musiclib talks to them like it would the real sites:

- **lightweight-mb** keeps a copy of MusicBrainz. Expect about 20 GB of disk.
- **lightweight-discogs** builds a copy of Discogs from its monthly data dump.
  Expect about 7 GB. Anything newer than the dump still comes from the real
  Discogs.

Both are optional, but if you plan to import a lot, you want them. Setting
them up is in [Your own MusicBrainz and Discogs](own-copies.md). They don't
update themselves: see [Keeping it up to date](usage.md#your-own-musicbrainz-and-discogs-copies).

### What about the full MusicBrainz setup?

You can also run the real thing with
[musicbrainz-docker](https://github.com/metabrainz/musicbrainz-docker). It
holds all of MusicBrainz (around 100 GB, even with search turned off) and is
the proper solution.

For musiclib today, it's barely better than lightweight-mb. musiclib only reads
a small part of what MusicBrainz stores, and lightweight-mb keeps that part.
So we recommend lightweight-mb: it's a fifth of the size and much simpler to
run.

If musiclib ever needs more MusicBrainz data, lightweight-mb will need a one
time migration to pick it up. That isn't planned, and it would be quick.

## The URL list

When you import a link, musiclib asks MusicBrainz if it knows that link. Many
links aren't there, and asking is slow. So musiclib keeps a list of every link
MusicBrainz knows (about 3.4 GB) and checks that first. Only the maybes go to
MusicBrainz.

Build it once with `mb_extract_urls`. musiclib finds it on its own in its data
folder. It works with the real MusicBrainz too, not just lightweight-mb. The
daily library update keeps it up to date.

One rule: the list must never be newer than the MusicBrainz copy it's used
with. Otherwise musiclib thinks MusicBrainz has links that it doesn't have
yet. With lightweight-mb, tell musiclib where to check, in `providers.yaml`:

```yaml
musicbrainz:
  base_url: http://127.0.0.1:5001/ws/2
  server_replication:
    url: http://127.0.0.1:5001/healthz
```

## Optional extras

- **libinference**, an add-on library that speeds up searches for similar
  songs on your GPU, and can run a trained model that spots duplicates. See
  [Setting it up](configuration.md#libinference-optional).
- **Edge server**, a second player you can leave running on another machine.
- **NRS**, a separate scoring app. musiclib works fine without it.
