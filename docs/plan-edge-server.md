# Edge server: listening while the PC is off

Status: implemented, awaiting deployment.

## Why

The full server lives on the PC with everything ingest needs: providers,
yt-dlp, the MusicBrainz mirror, embeddings. When the PC is off, nothing
plays. Playback itself never needs any of that: the browser plays YouTube,
SoundCloud, Nico and Spotify embeds directly, and the server only answers
queries and holds the playback session. So a small always-on VPS can serve
the player from a copy of the library.

The PC stays the **ground truth**. The VPS runs a separate binary,
`musiclib-edge`, which serves a working copy of the PC's library. User
edits made on the edge apply to that copy at once, and are also kept as
typed operations in an outbox. The PC applies them with the same code its
own handlers use, and the next copy it sends carries the result back.

## Scope

On the edge: browse, search, shuffle (with the NRS familiar mix, from a
frozen pool), the playback session, the play log, playlists, preferred
editions and sources, source privacy, recommendation profiles, and NRS
scores (queued for the PC).

Not on the edge: ingest, update, find-source, radio imports, jobs,
curation edits (relations, unmerge, edit song, display names), Last.fm,
Spotify and YouTube logins, MPRIS, Discord presence. Their `/api/` routes
answer `409 pc_only`, and the UI hides them (see Capabilities). Plays
replayed onto the PC keep their original time, so the PC's Last.fm
scrobbler picks them up (Last.fm accepts scrobbles up to 14 days old).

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

- `staging.db`: the PC's library, kept current by `sqlite3_rsync` (only
  changed pages travel). Never served.
- `library-<ms>.db`: the working copy, made with `VACUUM INTO` from
  staging at each swap. The old one is deleted after the swap.
- `edge.db`: the outbox and meta (epoch, next id, watermark, swap time,
  current file).
- `playback.json`, `recommend_profiles.json`, `nrs-pool.json`: the
  playback session (per server, never synced), the profiles, and the
  frozen pool.

Disk: about twice the library (2.8 GB today). No audio passes through the
VPS.

## Ops

| Op | Notes |
| --- | --- |
| `PlayStart`, `PlayProgress` | a later progress op replaces an unsent earlier one |
| `PlaylistCreate/Rename/Delete/Add/Remove/Reorder` | reorder is lenient on replay: known items keep the given order, others follow |
| `PreferEdition`, `PreferSource`, `SourcePrivacy` | |
| `RecommendProfiles { doc }` | carries its base revision; a conflict from the edge is rejected |
| `NrsScore { request }` | queued on the edge; the PC forwards it to NRS |

Each op has an outbox sequence, a random id and a time. Entries are named
by id and by their anchor pair (`EntryRef`), so they still resolve after an
identity split or merge. Rows the edge creates get ids from
`EDGE_ID_BASE = 1 << 40` up; the PC maps them to its own ids in
`edge_id_map`. `edge_op_applied` records every op the PC has seen (applied
or rejected), which makes applying idempotent and gives the watermark. Both
tables travel back to the edge inside the library copy.

`ops::apply` has four modes: `Direct` (PC handlers), `EdgeLive` (edits on
the edge), `EdgeRebuild` (replaying pending ops onto a new copy; lenient)
and `FromEdge` (the PC applying edge ops; lenient, maps ids).

## Sync

`scripts/edge-sync.py` in nrs-next, run by its `nrs-cron` job `edge-sync`
(hourly at :40):

1. `GET <edge>/api/edge/ops`, then `POST <pc>/api/edge/apply {epoch, ops}`.
   Ops that can't apply (entry gone, profiles conflict, NRS refused) are
   recorded as rejected (`GET /api/edge/rejected`) and don't stop the
   batch. An internal error (NRS down) stops it; the rest stay in the
   outbox for the next run.
2. `sqlite3_rsync musiclib.db <ssh>:<dir>/staging.db`.
3. `POST <edge>/api/edge/swap {nrs_pool, recommend_profiles}`. The edge
   copies staging, replays the ops above the copy's watermark (edits made
   during the sync), drops the settled ones from its outbox, and serves the
   new copy. A swap takes about 3 s; requests keep being served meanwhile.

A failed sync can always be rerun. Configuration (`NRS_EDGE_URL`,
`NRS_EDGE_SSH`, `NRS_EDGE_DIR`, …) is read from the environment or
`~/.config/musiclib-rs/edge.env`; without it the job is skipped.

## Capabilities

`GET /api/capabilities`: the PC answers `{"server":"primary",…}`; the edge
answers `{"server":"edge","ingest":false,"curation":false,"nrs":false,
"pending_ops":N,"snapshot":{"swapped_at":…,"watermark":…},…}`. The
frontend sets `html[data-server="edge"]`, hides Import, Jobs, the Spotify
panel and the Last.fm/YouTube settings, and shows "Always-on copy · synced
N h ago · M edits waiting for the PC" under the header.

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
- First sync: the PC's job sends the whole library once (about 1.4 GB);
  later syncs send only changed pages.
