# Edge server: listening while the PC is off

Status: implemented, awaiting deployment.

## Why

The full server lives on the PC with everything ingest needs: providers,
yt-dlp, the MusicBrainz mirror, embeddings. When the PC is off, nothing
plays. Playback itself never needs any of that: the browser plays YouTube,
SoundCloud, Nico and Spotify embeds directly, and the server only answers
queries and holds the playback session. So a small always-on VPS can serve
the player from a compact SQLite snapshot.

The PC stays the **ground truth**. The VPS runs a separate binary,
`musiclib-edge`, which serves a writable snapshot of the player data. User
edits made on the edge apply to that copy at once, and are also kept as
typed operations in an outbox. The PC applies them with the same code its
own handlers use, and the next copy it sends carries the result back.

## Scope

On the edge: browse, search, shuffle (with the NRS familiar mix, from a
frozen pool), the playback session, the play log, playlists, preferred
editions and sources, source privacy, recommendation profiles, and NRS
scores (queued for the PC). [Last.fm](lastfm.md) is optional on each server.
The optional [Discord SDK build](discord-edge.md) can share live edge playback.

Not on the edge: ingest, update, find-source, radio imports, jobs,
curation edits (relations, unmerge, edit song, display names),
YouTube login, MPRIS, and desktop Discord IPC. Their `/api/` routes
answer `409 pc_only`, and the UI hides them (see Capabilities). Plays
keep their original time. The PC can scrobble synced plays when the edge
has not already taken responsibility for that account.

The edge follows the snapshot’s signed-in or signed-out YouTube embed
setting. Only live plays on the PC can trigger server-side YouTube history
reports. Syncing the edge play log does not send those reports.

## Code

```
src/player/          shared by both binaries
  mod.rs             Core: the DB, PlaybackHub, profiles, familiar pool, op writer
  library.rs         read routes (moved from bin/server/player.rs) + SPA
  ops.rs             enum Op, apply(): the semantics of every basic edit
  outbox.rs          the edge's op log (edge.db)
  pool.rs            frozen NRS familiar pool
  plays.rs, playlists.rs, preferences.rs, privacy.rs, recommend_profiles.rs
                     handlers; their writes go through Core::submit(Op)
src/musicdb/edge.rs  edge_id_map, edge_op_applied on the PC's DB
src/bin/server/      PC server: its own routes, edge_sync.rs (/api/edge/apply)
src/bin/edge/        edge binary: storage, swap, stubs; the rest is library::route
frontend/index.html  shared; adapts via GET /api/capabilities
```

Handlers are not duplicated: anything both sides need lives in
`src/player/`. On the PC, `Writer::Direct` applies an op straight to the
DB. On the edge, `Writer::Edge` assigns ids, applies the op to the current
working copy and appends it to the outbox, under one lock.

## Edge storage (`--data-dir`, default `<data dir>/edge`)

The PC exporter (`scripts/edge-snapshot.sql`) reads a single
transaction from the full database. It builds a fresh SQLite file with
application id `MLED` and schema version 1. Pair ids are integers local to
that snapshot. They replace repeated strings on aliases, credits, artwork
and track lists. Views expose these to the shared player queries.
`MusicDb::open_edge` opens a small pool and skips PC schema migrations.
Credits arrive as the PC shows them, with the user's edits applied
([artist credits](ARTIST_CREDITS.md#the-users-edits)).

The PC builds search indexes and sends the resolved graph, display groups,
play log, playlists, preferences and YouTube playback mode. Import jobs,
matching indexes, link evidence, feedback, scrobble queues and unrelated
settings stay on the PC. The uploader refuses snapshots of 1 GB or more.

- `staging.db` holds the compact export. Only changed pages travel over
  SSH via `sqlite3_rsync`. The player never serves staging.
- `library-<ms>.db` is the writable working copy. SQLite backup copies
  staging pages without rebuilding indexes. After publication the server
  removes the previous working copy.
- `edge.db`: the outbox and meta (epoch, next id, watermark, swap time,
  current file), plus the edge Last.fm queue.
- `lastfm.json` holds the edge’s own optional Last.fm credentials.
- `discord.json` holds the optional Discord OAuth tokens on the edge.
- `spotify.json` holds the edge’s own Spotify client ID and refresh token.
- `playback.json`, `recommend_profiles.json`, `nrs-pool.json`: the
  playback session (per server, never synced), the profiles, and the
  frozen pool.

One measured library of 218,637 entries exported from 1,372 MiB to
169 MiB. Budget for two snapshots at rest and three during a swap, plus
SQLite journals and local state. No audio passes through the VPS.

## Ops

| Op | Notes |
| --- | --- |
| `PlayStart`, `PlayProgress` | a later progress op replaces an unsent earlier one |
| `LastfmClaim` | reserves submission on the edge for one account and play before progress arrives |
| `PlaylistCreate/Rename/Delete/Add/Remove/Reorder` | reorder is lenient on replay: known items keep the given order, others follow |
| `PreferEdition`, `PreferSource`, `SourcePrivacy` | |
| `RecommendProfiles { doc }` | carries its base revision; a conflict from the edge is rejected |
| `NrsScore { request }` | queued on the edge; the PC forwards it to NRS |

Each op has an outbox sequence, a random id and a time. Entries are named
by id and by their anchor pair (`EntryRef`), so they still resolve after an
identity split or merge. Rows the edge creates get ids from
`EDGE_ID_BASE = 1 << 40` up; the PC maps them to its own ids in
`edge_id_map`. An edge set up afresh hands out the same ids again, so the
map is kept per outbox epoch (the others wait in `edge_id_map_other`).
`edge_op_applied` records every op the PC has seen (applied
or rejected), which makes applying idempotent and gives the watermark. The snapshot
carries the id map and just the highest settled sequence per epoch.
The full ops and rejection details stay on the PC.

`ops::apply` has four modes: `Direct` (PC handlers), `EdgeLive` (edits on
the edge), `EdgeRebuild` (replaying pending ops onto a new copy; lenient)
and `FromEdge` (the PC applying edge ops; lenient, maps ids).

## Sync

`scripts/edge-sync.py`, run by the nrs-next `nrs-cron` job `edge-sync`
(hourly at :40):

1. `GET <edge>/api/edge/ops`, then `POST <pc>/api/edge/apply {epoch, ops}`,
   even with no ops: `epoch` also picks which edge's ids `edge_id_map` holds.
   Ops that can't apply (entry gone, profiles conflict, NRS refused) are
   recorded as rejected (`GET /api/edge/rejected`) and don't stop the
   batch. An internal error (NRS down) stops it; the rest stay in the
   outbox for the next run.
2. Export a temporary player database and run
   `sqlite3_rsync <temp>/musiclib.db <ssh>:<dir>/staging.db`. The basename
   keeps existing restricted SSH replica commands working.
3. `POST <edge>/api/edge/swap {snapshot_id, nrs_pool, recommend_profiles}`.
   The server checks the format and unique export id inside the same read
   transaction used for backup. This catches stale uploads even if no edits
   were sent. It replays pending ops, drops settled ones and publishes the
   new copy. A client disconnect does not cancel the swap.

When upgrading, deploy the new edge binary and restart the service with
the existing data directory. It resumes the last published library, even
a legacy one. Keep `edge.db` and the current file. Run `./dev cron run
edge-sync` in nrs-next. The sync checks `snapshot_version` on the ops
response before applying edits or uploading. An old edge must be upgraded
first. Startup never promotes an unconfirmed staging file.

A failed sync can always be rerun. Configuration (`NRS_EDGE_URL`,
`NRS_EDGE_SSH`, `NRS_EDGE_DIR`, …) is read from the environment or
`~/.config/musiclib-rs/edge.env`; without it the job is skipped.

## Capabilities

`GET /api/capabilities`: the PC answers `{"server":"primary",…}`; the edge
answers `{"server":"edge","ingest":false,"curation":false,"nrs":false,
"pending_ops":N,"snapshot":{"swapped_at":…,"watermark":…},…}`. The
frontend sets `html[data-server="edge"]`, hides Import, Jobs and the
YouTube settings, and shows "Always-on copy · synced
N h ago · M edits waiting for the PC" under the header. The PC also answers
`"credit_edits":true`: without it, the player offers no credit editing.

## Spotify playback

In the [Spotify dashboard](https://developer.spotify.com/dashboard), add the
edge player’s HTTPS root URL to your app’s redirect URIs. Keep the trailing
slash and any existing PC redirect. Copy the exact URL from the Spotify
panel in the player sidebar. Save the public Client ID there and choose
**Connect**. Playback uses the browser’s Web Playback SDK and
[requires Spotify Premium](https://developer.spotify.com/documentation/web-playback-sdk/tutorials/getting-started).

The VPS keeps its own login across restarts and snapshot swaps. The PC
login and the edge login are independent. Keep the player private because
anyone with access to it can obtain a short-lived Spotify access token and
control playback. Disconnecting signs out all devices using that server.

### The edge stream in the web player

Where `/api/capabilities` answers `"spotify_stream":true`, the web player
plays Spotify tracks from `/api/spotify/stream` in an `<audio>` element, with
no Spotify sign-in in the browser (`frontend/js/edge-spotify.js`). "Stream
Spotify from edge server" in Settings turns it off, back to the Web Playback
SDK; smart transitions only work with the SDK. A browser that can't play Ogg
Opus gets FLAC, and one that can't play either uses the SDK.

The edge's own player uses the stream on the same origin. The PC server
relays it when `NRS_EDGE_URL` (the variable `edge-sync.py` uses, here in the
server's environment or `.env`) names the edge, such as
`NRS_EDGE_URL=https://musiclib-edge.<tailnet>.ts.net`. Unset, there is no
such route.

The edge has one Spotify player, so a phone and the PC cannot stream
different songs at once: the newest request wins. The other stream ends
early, and that player pauses with a message instead of skipping. The web
player pauses the edge by closing its stream (the edge acts 1.5 s later), not
through `/api/spotify/stream/pause`, which would also stop what another
device has started since.

## Deployment

- Package: `packages.<system>.musiclib-edge` (only the `edge` binary,
  without default features). NixOS module: `nixosModules.edge`
  (`services.musiclib-edge`: systemd unit, a `musiclib-edge` user the
  PC's sync logs in as, `sqlite-rsync` on the PATH).
- Reachable only over the tailnet: `tailscale serve --bg 4610`. The player
  has no login; never bind it to a public address.
- On a non-NixOS VPS: `nix copy` the package's closure, run
  `musiclib-edge --data-dir … --listen 127.0.0.1:4610` under systemd, and
  install `sqlite3_rsync` for the sync user.
- First sync: the PC sends the compact snapshot. Later syncs send changed pages.

### Updating an existing Debian installation

Run `./deploy-edge` here or `./dev deploy-edge` from nrs-next. The command
builds the [Discord-enabled package](discord-edge.md) locally and copies
the exact result to the VPS. SSH can prompt for the key passphrase once.
The service restarts briefly when the build changes. Library sync and
account sign-ins stay separate.

Put the admin connection in `~/.config/musiclib-rs/deploy.ssh` (or under
`$XDG_CONFIG_HOME`). Use the SSH host and key you already use for Nix
copies. The restricted sync key cannot deploy.

```sshconfig
Host musiclib-deploy
    HostName vps.example.org
    User deploy
    IdentityFile ~/.ssh/vps
    IdentitiesOnly yes
```

The VPS needs Python 3, an existing Nix root at `/opt/musiclib-edge`,
a loaded library, and `musiclib-edge.service` listening on localhost
port 4610. The admin account must already be able to run the Nix store
copy and root commands and restart the service with noninteractive sudo.
The deployment does not modify sudoers, SSH access, or firewall settings.

- `./deploy-edge --dry-run` builds and shows the SSH destination without
  opening a connection.
- Activation pins the prior package at `/opt/musiclib-edge.previous`.
  It checks the loaded library and Discord, Last.fm and Spotify endpoints.
  A failed restart or health check triggers a switch back and a nonzero exit.
- `./deploy-edge --rollback` switches back manually without building or
  copying anything. This restores the package only. It leaves the data
  directory and OAuth credentials in place.
