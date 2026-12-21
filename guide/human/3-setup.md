# Setup & command cheat sheet (AI-written, will rewrite)

This is the "just give me the commands" companion to
[1-architecture.md](1-architecture.md) and [2-legal.md](2-legal.md). Skip any
section you don't need — the only truly mandatory pieces are config files, keys
for the providers you care about, and the main server.

> If you already run the full `nrs-next` stack, `./dev` handles starting
> `musiclib`, both helpers, the cron jobs, and (via your user override) the
> local mirrors + `omecon` for you.

## 1. Config & keys

Config lives in `~/.config/musiclib-rs/` on Linux (override with
`MUSICLIB_CONFIG_DIR`). Copy the starter files in first:

```sh
mkdir -p ~/.config/musiclib-rs/fetch_options
cp config/providers.example.yaml ~/.config/musiclib-rs/providers.yaml
cp config/http.example.yaml      ~/.config/musiclib-rs/http.yaml
cp config/fetch_options/*.yaml   ~/.config/musiclib-rs/fetch_options/
```

Don't skip `http.yaml` — without it you will slam MusicBrainz and get `503`s.

Create `.env` in the `musiclib-rs` repo root (gitignored) with whichever keys
you actually use:

```env
YOUTUBE_API_KEY=
SPOTIFY_CLIENT_ID=
SPOTIFY_CLIENT_SECRET=
DISCOGS_USER_TOKEN=
MUSICBRAINZ_TOKEN=
METABRAINZ_ACCESS_TOKEN=

YTDLP_SERVER_URL=http://127.0.0.1:3000
YTMUSICAPI_SERVER_URL=http://127.0.0.1:9001

# Optional
SOLOIST_WS=                    # e.g. <tailnet-ip>:9090 if Soloist runs on VPS
MUSICLIB_CORS_ORIGINS=         # exact origin(s) of the hosted PWA, comma-separated
TYPESAFE_API_KEY=              # optional Jev refinement for soft-dedup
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

### Option A: `nrs-next` launcher (how this setup actually runs)

Keep `nrs-next`, `musiclib-rs`, and `nrs-anime-store-go` next to each other:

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

### Option B: Standalone (no `nrs-next`)

Enter the Nix shell (`nix develop` or `direnv allow`) and run the three
processes yourself:

```sh
# 1. yt-dlp helper (SoundCloud / Niconico metadata)
cargo run --release --bin ytdlp_server

# 2. ytmusicapi helper (YouTube Music metadata & radio)
uv run src/bin/ytmusicapi_server.py

# 3. Main server (http://127.0.0.1:4600)
cargo run --release --features ffi-system --bin server -- --listen 127.0.0.1:4600
```

Drop `--features ffi-system` if you don't care about `match.rhai` /
`libinference.so`.

To run the local Last.fm-like dashboard (`omecon`, separate repo):

```sh
cd ../omecon
nix develop path:. -c uv run server.py --player-url http://localhost:4600 --port 4670
```

To update `yt-dlp` and `ytmusicapi` pins when YouTube breaks them:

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

Simple threshold script (no ML, no GPU):

```sh
cp config/match.example.rhai ~/.config/musiclib-rs/match.rhai
```

Or install [`learned-matcher`](https://github.com/nrs-org/learned-matcher) (v20
model + Vulkan `libinference.so`):

```sh
# Download published v20 model bundle (from musiclib-rs root)
B=data/learned-matcher/bundle/v20
hf download gbnam8/musiclib-learned-matcher --local-dir "$B" --exclude README.md
hf download gbnam8/jp-music-title-encoder config.json tokenizer.json \
  model.safetensors model-f16.gguf --local-dir "$B/encoder"

# Symlink scripts & build libinference.so behind a Nix GC root
cd ~/.config/musiclib-rs
for f in jev.rhai jev csv.rhai; do ln -sfn ~/dev/nrs-org/learned-matcher/rhai/$f; done
ln -sfn ~/dev/nrs-org/learned-matcher/rhai/match.v20.rhai match.rhai
nix build ~/dev/nrs-org/learned-matcher -o ~/.local/share/musiclib-rs/inference
ln -sfn ~/.local/share/musiclib-rs/inference/lib/libinference.so
```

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

2. Sync target (`~/.config/musiclib-rs/edge.env`, read by `nrs-next/scripts/edge-sync.py`):

```env
NRS_EDGE_URL=https://musiclib-edge.<tailnet>.ts.net
NRS_EDGE_SSH=musiclib-edge@vps
NRS_EDGE_RSYNC_EXE=sqlite3_rsync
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
