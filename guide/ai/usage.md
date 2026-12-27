# Using musiclib

## Getting started

Install it, add your keys, start the helpers and the server, then import
something.

**1. Install.** With Nix, from a checkout of the repo:

```sh
nix run .            # the server
nix run .#ytdlp-server       # helper: SoundCloud and Niconico
nix run .#ytmusicapi-server  # helper: YouTube Music
```

Without Nix, build with `cargo build --release` and see the
[developer guide](../../docs/DEV.md#prerequisites). Nix names the programs
`musiclib-server`, `musiclib-import` and so on. Cargo leaves off the
`musiclib-` prefix. This guide uses the Nix names.

**2. Add your keys and `http.yaml`.** Follow [Setting it up](configuration.md).
The `http.yaml` part matters: skip it and MusicBrainz will refuse most of your
requests.

**3. Start the helpers** you need, each in its own terminal. Skip them if you
only use YouTube, Spotify, MusicBrainz and Discogs. Run the YouTube Music
helper with `HOST=127.0.0.1`, or it listens on every network interface.

**4. Start the server** and open <http://127.0.0.1:4600>.

**5. Import something.** Go to **Add**, paste a link (an artist works well),
pick **Quick (one level deep)** and press **Start import**. Watch it in the
**Activity** panel on the same page. A first artist takes a few minutes,
because MusicBrainz allows one request a second.

Next: the [player](player.md), [following artists](following-artists.md) and
the [presets](following-artists.md#fetch-presets).

## Keeping it up to date

New songs get released all the time. musiclib can check for them for you, but
it won't do it on its own. You need to ask it once a day.

The easiest way is a cron job. Add this line with `crontab -e`:

```cron
0 6 * * * curl -s -X POST http://127.0.0.1:4600/api/update -d '{}'
```

That runs the update every day at 6 am. You can watch it in the **Activity**
panel on the Add page.

If an update is already running, musiclib just says so and carries on. Nothing
breaks. An update with no [roots](following-artists.md#update-roots) has
nothing to do and answers "no roots to update", so add one first.

Prefer systemd? A timer that runs the same `curl` command works too.

The update also brings the [URL list](architecture.md#the-url-list) up to date
first, so there's nothing extra to schedule for it. It needs your MusicBrainz
access token in `METABRAINZ_ACCESS_TOKEN`.

### Your own MusicBrainz and Discogs copies

If you run [your own copies](own-copies.md), they don't update themselves. Set
up two more jobs.

**MusicBrainz**, every hour. It needs your MusicBrainz access token in
`METABRAINZ_ACCESS_TOKEN`.

```cron
10 * * * * lightweight-mb sync --db /path/to/musicbrainz.db
```

**Discogs**, once a week. Discogs publishes a new dump every month. If there's
nothing new, the job finishes right away and does nothing.

```cron
0 4 * * 1 lightweight-discogs sync --storage zstd --db /path/to/discogs.db --tmp-dir /path/to/tmp --reload-url http://127.0.0.1:5002/_reload
```

The `--reload-url` tells the running Discogs server to pick up the new data.
Make sure `--tmp-dir` has plenty of free space; the import needs it.

Running NRS's dev stack? Its `nrs-cron` already does all of this, including
the library update. Don't add these jobs on top.

## Last.fm

Open **Settings → Last.fm**. Create an API application at
<https://www.last.fm/api/account/create>, save its key and secret, then press
**Connect Last.fm**, **Authorize on Last.fm**, and **Finish connecting**.

After that, plays are scrobbled once you've heard half a track or four
minutes. Old plays aren't uploaded. Details are in
[Last.fm scrobbling](../../docs/lastfm.md).

musiclib keeps its own listening history. To bring in your old Last.fm
history, so it's all in one place and you can query it or build your own
Last.fm-style pages without an outside service, there's a one-time script,
`scripts/lastfm-backfill.py`. It reads a Last.fm export. It's in the nrs-next
repo for now and will move here.

## Away from home

- **[The edge server](edge-server.md):** a small second server on a cheap VPS,
  so you can play music when your PC is off.
- **[The phone app and Discord](web-app-and-discord.md):** install the player on
  your phone, and show what you're playing in Discord.

## Keep it private

musiclib has no login. Anyone who can reach it can import, change and delete
your library, control playback, and use the accounts you connected, like
Spotify. So don't put it on the open internet.

Put every server behind something private, such as Tailscale, a VPN or a
firewall. That includes the PC server, the [edge server](edge-server.md) and the
helpers. By default the server only listens on your own machine
(`127.0.0.1`), and the YouTube Music helper listens on everything unless you
set `HOST=127.0.0.1`.

## Upgrading

musiclib doesn't migrate the database for you. If a new version changes the
tables, you have to change your database yourself. An AI assistant can help.
Always back up first, and read what changed before you run anything.

To restore a backup, stop the server, replace `musiclib.db` with the backup, and
delete `musiclib.db-wal` and `musiclib.db-shm` next to it.

## With or without NRS

[NRS](https://github.com/nrs-org) is a separate app for scoring music and
other entries. musiclib works fully without it. The two connect in two ways,
both over plain HTTP on your machine:

- **musiclib serves NRS.** NRS can look up, search and import musiclib's songs.
  The artist credits it gets are described in
  [artist credits](../../docs/ARTIST_CREDITS.md).
- **The player talks to NRS.** This adds your NRS scores to the shuffle mix,
  score and relations tabs on the Playing page, a duplicate warning, and
  listening time sent to NRS.

Without NRS, those extras are simply missing. The player hides their tabs.
By default the player looks for NRS at `127.0.0.1:3737`. If something else
uses that port, set `--nrs-url`, or build without the `nrs` feature. See
[Choosing features](#choosing-features).

### Choosing features

The server is built from parts you can leave out:

| Feature | What it adds |
| --- | --- |
| `player` | The web player |
| `store_protocol` | The server NRS talks to |
| `nrs` | The player's NRS extras (needs `player`) |
| `media_controls` | Media keys |
| `discord_presence` | Discord status |

All are on by default. To drop NRS:

```sh
cargo build --release --bin server --no-default-features \
  --features player,media_controls,discord_presence
```

## Your data

musiclib keeps its files in three folders (Linux paths shown; the
[config page](configuration.md) has macOS):

| Folder | What's in it | If you lose it |
| --- | --- | --- |
| `~/.config/musiclib-rs/` | Your config and scripts | You set them up again |
| `~/.local/share/musiclib-rs/` | `musiclib.db`, your library | Everything you imported and fixed is gone |
| `~/.cache/musiclib-rs/` | Answers saved from the sites | Nothing important, but refetching is slow |

Back up `musiclib.db`. Use SQLite's own backup so it's safe while the server
runs:

```sh
sqlite3 ~/.local/share/musiclib-rs/musiclib.db ".backup 'musiclib-backup.db'"
```

The same data folder also holds the [URL list](architecture.md#the-url-list),
`mb_mirror.db`, which you can rebuild with `mb_extract_urls`, and an
`embeddings.db` cache.

## When something goes wrong

- **A source never shows up.** Its key is missing. musiclib skips it and
  prints a warning when it starts.
- **Discogs entries fail with "401 Unauthorized".** Add `DISCOGS_USER_TOKEN`.
- **MusicBrainz entries fail with "503".** You're missing `http.yaml`.
  See [Setting it up](configuration.md#3-httpyaml).
- **An import "succeeded" but some entries failed.** The Activity panel and
  the server's log list which ones, and why.
- **SoundCloud, Niconico or YouTube Music don't work.** Check that their helper
  is running.
- **The update says one is already running.** That's fine; wait for it.
- **The update stops about MusicBrainz.** The URL list is meant to stay behind
  your MusicBrainz copy. If the copy fell behind, sync it first.
- **The update stops partway.** It has a daily YouTube budget (8000 units by
  default) and carries on tomorrow.
- **NRS tabs are missing.** Expected when NRS isn't running.
- **On the edge, something says "pc only".** Importing and fixing entries only
  work on your PC.

## Command line tools

Every binary takes `--help`. The Nix names start with `musiclib-`.

| Tool | What it does |
| --- | --- |
| `server` | The player and its API |
| `import` | Imports links; `--update` runs the library update |
| `dedup` | Re-applies your Unmerge splits to the library |
| `softmatch` | Runs `match.rhai` over the whole library; dry run unless `--apply`. It already runs after every import, so you rarely need it |
| `mb_extract_urls` | Builds the URL list from a MusicBrainz dump |
| `mb_sync_replication` | Brings the URL list up to date |
| `mb_fetch_replication`, `mb_apply_replication` | The same, one step at a time |
| `ytdlp_server` | The yt-dlp helper |
| `migrate_http_cache` | Shrinks the saved site answers (stop the server first) |
| `backfill_pair_extra` | One-time: stores facts importers only started keeping later: `topic-credits` for YouTube Topic videos, `members` for MusicBrainz groups |
| `repair_edition_parents`, `repair_multi_work` | One-time repairs; `docs/` says when you need them |
| `update_fixtures` | For developers, refreshes test data |
