# Setup & command cheat sheet (AI-written, will rewrite)

This is the "just give me the commands" companion to
[1-architecture.md](1-architecture.md) and [2-legal.md](2-legal.md). Skip any
section you don't need — the only mandatory pieces are provider API keys in
`.env` and the main server (starter config files are auto-generated on first
run).

> If you also run the full `nrs-next` stack, see **Option B** in section 2 —
> `./dev` composes `musiclib-rs`'s `process-compose.yaml` + overlays for you.

## 1. Config & keys

Config lives in `~/.config/musiclib-rs/` on Linux (override with
`MUSICLIB_CONFIG_DIR`). On first startup, `server` automatically creates
starter `providers.yaml`, `http.yaml`, and `fetch_options/*.yaml` there if they
don't exist yet (never overwriting existing files).

Create `.env` in the `musiclib-rs` repo root (gitignored) with whichever keys
you actually use:

```env
YOUTUBE_API_KEY=
SPOTIFY_CLIENT_ID=
SPOTIFY_CLIENT_SECRET=
DISCOGS_USER_TOKEN=
MUSICBRAINZ_TOKEN=
METABRAINZ_ACCESS_TOKEN=

# Optional (auto-injected by compose/ytdlp.yaml & compose/ytmusicapi.yaml)
# YTDLP_SERVER_URL=http://127.0.0.1:3000
# YTMUSICAPI_SERVER_URL=http://127.0.0.1:9001

# Optional
# MUSICLIB_PORT=4600
# MUSICLIB_CARGO_FEATURES=       # e.g. ffi-system, or store_protocol,nrs,ffi-system
# SOLOIST_WS=                    # e.g. <tailnet-ip>:9090 if Soloist runs on VPS
# MUSICLIB_CORS_ORIGINS=         # exact origin(s) of the hosted PWA, comma-separated
# TYPESAFE_API_KEY=              # optional Stage-3 Jev refinement for soft-dedup
```

If you're using the self-hosted mirrors (section 3), point `providers.yaml` at
them:

```yaml
musicbrainz:
  base_url: http://127.0.0.1:5001/ws/2
  server_replication:
    url: http://127.0.0.1:5001/healthz
discogs:
  base_url: http://127.0.0.1:5002
```

More detail: [configuration.md](../ai/configuration.md) and
[`docs/CONFIG_REFERENCE.md`](../../docs/CONFIG_REFERENCE.md).

## 2. Running the PC stack

### Option A: Standalone (no `nrs-next`)

Build the player stylesheet once on a fresh clone (`ui.css` isn't committed):

```sh
npm --prefix web ci && npm --prefix web run build
```

[`process-compose.yaml`](../../process-compose.yaml) defaults to the **ToS-clean**
stack (`musiclib` alone on `:4600`, with NRS features compiled out by default).
Optional and unofficial services live as composable overlays under
[`compose/`](../../compose/) — layer whichever ones you want with `-f` (or set
`PC_CONFIG_FILES` in your shell):

| Overlay | Purpose | ToS note |
| --- | --- | --- |
| [`compose/ytdlp.yaml`](../../compose/ytdlp.yaml) | SoundCloud & Niconico metadata (`:3000`) | Unofficial — see [2-legal.md](2-legal.md) |
| [`compose/ytmusicapi.yaml`](../../compose/ytmusicapi.yaml) | YT Music search, radio & history (`:9001`) | Unofficial — see [2-legal.md](2-legal.md) |
| [`compose/learned-matcher.yaml`](../../compose/learned-matcher.yaml) | ML soft-dedup via Rhai FFI (no daemon) | Local only |
| [`compose/lightweight-mb.yaml`](../../compose/lightweight-mb.yaml) | Self-hosted MusicBrainz mirror (`:5001`) | Official CC0 dump |
| [`compose/lightweight-discogs.yaml`](../../compose/lightweight-discogs.yaml) | Self-hosted Discogs mirror (`:5002`) | Official CC0 dump |
| [`compose/omecon.yaml`](../../compose/omecon.yaml) | Local listening-stats dashboard (`:4670`) | Local only |

```sh
# ToS-clean default (musiclib only)
process-compose up

# Opt in to unofficial helpers + ML matcher
process-compose \
  -f process-compose.yaml \
  -f compose/ytdlp.yaml \
  -f compose/ytmusicapi.yaml \
  -f compose/learned-matcher.yaml \
  up

# Also layer self-hosted mirrors / dashboard (set MB_MIRROR_DB, DISCOGS_MIRROR_DB in .env)
process-compose \
  -f process-compose.yaml \
  -f compose/ytdlp.yaml \
  -f compose/ytmusicapi.yaml \
  -f compose/learned-matcher.yaml \
  -f compose/lightweight-mb.yaml \
  -f compose/lightweight-discogs.yaml \
  -f compose/omecon.yaml \
  up
```

Each overlay injects its own env vars (`YTDLP_SERVER_URL`,
`YTMUSICAPI_SERVER_URL`, `MUSICLIB_MATCH_SCRIPT`, etc.) and `depends_on` into
`musiclib`, so toggling them on/off needs no config edits.

Or skip `process-compose` completely:

```sh
# Nix (builds ui.css + server automatically)
nix run github:nrs-org/musiclib-rs -- --listen 127.0.0.1:4600

# Or raw Cargo (after building ui.css above)
cargo run --release --bin server -- --listen 127.0.0.1:4600
```

Open `http://127.0.0.1:4600`. To reach your PC server from your phone or the
hosted PWA, expose it over Tailscale (never public — there is no login):

```sh
tailscale serve --bg 4600
```

### Option B: `nrs-next` launcher (full NRS stack)

Keep `nrs-next`, `musiclib-rs`, and `nrs-anime-store-go` next to each other.
`./dev` automatically layers `musiclib-rs/process-compose.yaml` +
`compose/ytdlp.yaml` + `compose/ytmusicapi.yaml` under `nrs-next`'s overlay
(compiling `musiclib` with `--features store_protocol,nrs,ffi-system`):

```sh
cd ../nrs-next
./dev up -D              # build & start in background (enters Nix shell automatically)
./dev status             # health check
./dev attach             # process-compose TUI
./dev logs musiclib      # tail logs (also: ytdlp, ytmusicapi, nrs-cron, ...)
./dev restart musiclib   # rebuild & restart one service
./dev down               # stop everything
```

Scheduled jobs live in `nrs-cron` (`nrs-next/scripts/nrs-cron.py`):

```sh
./dev cron status
./dev cron run edge-sync
./dev cron run mb-replication
./dev cron run discogs-sync
./dev cron run musiclib-update
./dev cron run lastfm-backfill
```

To add extra local services (like `lightweight-mb`, `lightweight-discogs`, and
`omecon`), put a process-compose override at
`~/.config/nrs-stack/process-compose.yaml`.

To update `yt-dlp` and `ytmusicapi` Nix pins when YouTube breaks them:

```sh
cd ../nrs-next
scripts/update-scrapers.py
./dev down && nix develop -c ./dev up -D
```

## 3. Self-hosted mirrors (optional, ~30 GB total)

Full details: [own-copies.md](../ai/own-copies.md). You can skip all of this, but
big imports on public APIs are brutally slow.

### MusicBrainz (`lightweight-mb`, ~20 GB)

Download `mbdump.tar.bz2`, `mbdump-derived.tar.bz2`, and
`mbdump-cover-art-archive.tar.bz2` from
[MusicBrainz downloads](https://musicbrainz.org/doc/MusicBrainz_Database/Download),
then:

```sh
cd ../lightweight-mb
make build
bin/lightweight-mb import-dump --db /path/to/musicbrainz.db \
  mbdump.tar.bz2 mbdump-derived.tar.bz2 mbdump-cover-art-archive.tar.bz2
bin/lightweight-mb inspect --db /path/to/musicbrainz.db

# Serve
bin/lightweight-mb serve --db /path/to/musicbrainz.db --listen 127.0.0.1:5001

# Replicate updates (needs METABRAINZ_ACCESS_TOKEN)
bin/lightweight-mb sync --db /path/to/musicbrainz.db
```

### MusicBrainz URL list (`mb_mirror.db`, ~3.3 GB)

```sh
# From the same mbdump.tar.bz2 (omit the path to let it download)
cargo run --release --bin mb_extract_urls -- /path/to/mbdump.tar.bz2
```

Remember: `mb_mirror.db` must never be newer than your `lightweight-mb` mirror.

### Discogs (`lightweight-discogs`, ~7 GB)

Streams the monthly CC0 dump straight into a zstd SQLite DB (needs lots of
`--tmp-dir` space while importing):

```sh
cd ../lightweight-discogs
make build compression
bin/lightweight-discogs sync --storage zstd --db /path/to/discogs.db \
  --tmp-dir /path/to/tmp --reload-url http://127.0.0.1:5002/_reload
bin/lightweight-discogs serve --db /path/to/discogs.db \
  --listen 127.0.0.1:5002 --upstream https://api.discogs.com
```

## 4. Soft-dedup / `learned-matcher` (optional)

Simple threshold script (no ML, no GPU — no copying needed):

```sh
MUSICLIB_MATCH_SCRIPT=config/match.example.rhai process-compose up
```

Or install [`learned-matcher`](https://github.com/nrs-org/learned-matcher) (v20
model + Vulkan `libinference.so`):

```sh
# 1. Clone & build libinference.so (creates ../learned-matcher/result/lib/libinference.so)
git clone https://github.com/nrs-org/learned-matcher ../learned-matcher
nix build ../learned-matcher -o ../learned-matcher/result

# 2. Download published v20 model bundle (from musiclib-rs root)
B=data/learned-matcher/bundle/v20
hf download gbnam8/musiclib-learned-matcher --local-dir "$B" --exclude README.md
hf download gbnam8/jp-music-title-encoder config.json tokenizer.json \
  model.safetensors model-f16.gguf --local-dir "$B/encoder"

# 3. Layer the overlay — no copying or symlinks needed
process-compose -f process-compose.yaml -f compose/learned-matcher.yaml up
```

Override paths via `LEARNED_MATCHER_DIR`, `MUSICLIB_MATCH_SCRIPT`,
`MUSICLIB_INFERENCE_LIB`, and `MUSICLIB_MATCHER_BUNDLE` in `.env` if your
layout differs. (The old `<config_dir>/match.rhai` symlink setup still works as
a fallback when `MUSICLIB_MATCH_SCRIPT` is unset.)

## 5. Edge server on a VPS (optional)

Full design notes: [`docs/plan-edge-server.md`](../../docs/plan-edge-server.md).
The player has **no login**, so only ever expose it over Tailscale:

```sh
tailscale serve --bg 4610
```

### SSH & sync config (on PC)

1. Admin deploy SSH host (`~/.config/musiclib-rs/deploy.ssh`):

```sshconfig
Host musiclib-deploy
    HostName vps.example.org
    User deploy
    IdentityFile ~/.ssh/vps
    IdentitiesOnly yes
```

2. Sync target (`~/.config/musiclib-rs/edge.env`, read by [`scripts/edge-sync.py`](../../scripts/edge-sync.py)):

```env
NRS_EDGE_URL=https://musiclib-edge.<tailnet>.ts.net
NRS_EDGE_SSH=musiclib-edge@vps
NRS_EDGE_RSYNC_EXE=sqlite3_rsync
```

Run a sync manually (or put it on a cron/systemd timer):

```sh
python3 scripts/edge-sync.py
```

### Deploy / update `musiclib-edge` (Debian + Nix VPS)

Put `DiscordSocialSdk-1.11.25595.zip` in `~/Downloads` (or set
`DISCORD_SDK_ZIP`) if you want Discord Rich Presence
([`docs/discord-edge.md`](../../docs/discord-edge.md)), then:

```sh
./deploy-edge --dry-run    # build locally & print SSH target
./deploy-edge              # build, nix copy, switch /opt/musiclib-edge, health-check
./deploy-edge --rollback   # restore /opt/musiclib-edge.previous
```

(Same commands work from `nrs-next` as `./dev deploy-edge ...`.)

On a **NixOS** VPS, use `nixosModules.edge` (`services.musiclib-edge`) from
[`flake.nix`](../../flake.nix) instead — see [`nix/edge-module.nix`](../../nix/edge-module.nix).

### Spotify Soloist on the VPS (optional, for Spotify radio)

Builds expire every **90 days** (exit code `10`). Uses `deploy.ssh`:

```sh
scripts/edge-soloist.sh setup    # once: push pkg, copy paired login, enable systemd unit
scripts/edge-soloist.sh status   # check unit + login
scripts/edge-soloist.sh update   # push newer nixpkgs#soloist & restart (before 90d!)
scripts/edge-soloist.sh reauth   # re-pair on PC LAN & rsync session to VPS
```

Don't run Soloist on both PC and VPS with the same data dir — point the PC at
the VPS via `SOLOIST_WS=<tailnet-ip>:9090`.

### YouTube radio phone relay on the VPS (optional)

Runs `ytmusicapi-server` on VPS loopback `:9001` with
`YT_RELAY_URL=http://127.0.0.1:4610/api/relay/fetch`
([`docs/plan-yt-relay.md`](../../docs/plan-yt-relay.md)):

```sh
scripts/edge-yt-relay.sh setup            # once: install systemd unit & edge drop-in
scripts/edge-yt-relay.sh cookies [FILE]   # copy youtube-cookies.txt (0600) & restart
scripts/edge-yt-relay.sh status           # check helper + relay (503 = no phone connected)
scripts/edge-yt-relay.sh update           # push updated helper & restart
```

Run `./deploy-edge` after initial `setup` so the edge picks up
`YTMUSICAPI_SERVER_URL`.

## 6. Hosted PWA on Cloudflare (optional)

Static site only — no data passes through Cloudflare; the browser connects
straight to your servers over Tailscale ([`docs/hosted-pwa.md`](../../docs/hosted-pwa.md)).

```sh
# Once: authenticate cf CLI (run inside dist/musiclib or with npx cf@latest)
npx --yes cf@latest auth login

# Build & publish (from musiclib-rs, or `./dev deploy-frontend` from nrs-next)
./deploy-frontend --dry-run
./deploy-frontend
```

Then:
- Set `MUSICLIB_CORS_ORIGINS=https://musiclib-rs.<account>.workers.dev` on both
  PC and edge servers.
- Add that origin (with trailing `/`) as a redirect URI in the Spotify dashboard
  if you use Spotify playback.

## 7. Android app

Two APK variants are built by [`.github/workflows/android.yml`](../../.github/workflows/android.yml):
- `plain` — uses the Android Tailscale app
- `tailnet` — bundles an embedded userspace Tailscale node (`tsnet.aar`, no
  Tailscale app needed)

Tagging `v*` publishes signed debug & release APKs to GitHub Releases (easy to
track with Obtainium):

```sh
git tag v0.2.1-beta.16
git push origin v0.2.1-beta.16
```

Requires the `MUSICLIB_KEYSTORE_B64` repo secret for release tags (matching the
fingerprint registered in your Spotify dashboard). For local builds, enter
`nix develop .#android` (big unfree SDK download).
