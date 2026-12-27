# CLAUDE.md

This file provides guidance to Claude Code (claude.ai/code) when working with code in this repository.

## Commands

```bash
# Build / test / lint
cargo build
# The player stylesheet is generated, not committed (Nix builds it itself):
npm --prefix web install && npm --prefix web run build   # before cargo run on a fresh checkout
cargo test
cargo test <test_name>     # run a single test
cargo clippy

# Refresh checked-in API fixtures from real APIs (needs creds in .env)
cargo run --bin update_fixtures
cargo run --bin update_fixtures -- fixtures.yaml <filter>   # filter by path/url/backend

# End-to-end import (scripts/import.sh is a worked example)
RUST_LOG=musiclib_rs=info,import=info cargo run --bin import -- <url>... [--url-file urls.txt] \
  --fetch-options config/fetch_options/fetch_discography.yaml

# Update: refresh growing listings (uploads, discographies) instead of
# serving their snapshots; --refresh=full refetches everything
cargo run --bin import -- --refresh <url> --fetch-options <name>
cargo run --release --bin import -- --update   # daily cron: the player's update roots (docs/plan-update-roots.md)
cargo run --release --bin import -- --update --full   # walk every root in full instead of pruning known pairs (docs/plan-fast-update.md)

# Record every identity link on an existing DB, then let re-imports split
# entries a removed link disconnects (docs/plan-identity-retraction.md)
cargo run --release --bin import -- --backfill-links --skip-softmatch

# Re-apply violated dedup barriers to an existing DB (no new URLs ingested);
# --list prints them, --import-yaml <files|dirs> stores old YAML barrier files
RUST_LOG=musiclib_rs=info,dedup=info cargo run --bin dedup

# MusicBrainz local mirror (URL table only)
cargo run --release --bin mb_extract_urls -- <mbdump.tar.bz2|-> -d mb_mirror.db
cargo run --bin mb_sync_replication -- -d mb_mirror.db   # incremental catch-up, never past a self-hosted server (musicbrainz.server_replication)
cargo run --bin mb_apply_replication -- replication-<N>-v2.tar.bz2   # apply one packet
cargo run --bin mb_apply_replication -- --undo replication-<N>-v2.tar.bz2  # undo last packet
```

Builds that run soft-dedup on a real library (`import`, `softmatch`, `server`) need `--features ffi-system`, which is off by default. Without it the match script can't open the learned matcher's `libinference.so`. Plain builds are fine for tests.

A `flake.nix` provides a dev shell with rustc/cargo/clippy/sqlite + pre-commit hooks (rustfmt, nixfmt, statix, EOL/whitespace fixers).

### App directories

Default paths follow XDG / OS conventions via the `directories` crate (`src/app_dirs.rs`):

| Purpose | Function | Typical Linux path |
|---|---|---|
| Config files | `app_dirs::config_dir()` | `~/.config/musiclib-rs/` |
| Cache | `app_dirs::cache_dir()` | `~/.cache/musiclib-rs/` |
| Data / DB | `app_dirs::data_dir()` | `~/.local/share/musiclib-rs/` |

Default paths for each binary:

| Binary | Default path |
|---|---|
| `import` / `dedup` — music DB | `<data_dir>/musiclib.db` |
| `mb_extract_urls` / `mb_apply_replication` — MB mirror | `<data_dir>/mb_mirror.db` |
| `providers.yaml` | `<config_dir>/providers.yaml` |
| `http.yaml` | `<config_dir>/http.yaml` |
| fetch-options (name only) | `<config_dir>/fetch_options/<name>` |

Copy `config/providers.example.yaml` → `<config_dir>/providers.yaml` and `config/http.example.yaml` → `<config_dir>/http.yaml`, then edit. The relevant env vars are: `YOUTUBE_API_KEY`, `SPOTIFY_CLIENT_ID`/`SPOTIFY_CLIENT_SECRET`, `MUSICBRAINZ_TOKEN`, `MUSICBRAINZ_BASE_URL`, `MUSICBRAINZ_MIRROR_DB`, `DISCOGS_USER_TOKEN`, `YTDLP_SERVER_URL`, `YTMUSICAPI_SERVER_URL`, plus `METABRAINZ_ACCESS_TOKEN` for replication.

## Architecture

`musiclib-rs` aggregates music metadata from multiple external sources (YouTube Data API, Spotify, MusicBrainz, Discogs, SoundCloud, NicoVideo, local files, yt-dlp) into a unified type system, and imports it into a SQLite "music library" DB. The library half lives under `src/` (consumed via `lib.rs`); driver binaries are in `src/bin/` (declared in `Cargo.toml` — `autobins = false`).

### Provider model (`src/providers/`)

The central abstractions in `providers/mod.rs`:

- **`CanonicalizeProvider`** — given `(source_key, identifier)`, returns `Option<CanonicalizeResult>` with a canonical `(source_key, identifier)` plus an `external_type` label (e.g. `"youtube:video"`, `"musicbrainz:recording"`). Backends return `None` for shapes they don't own. Note: `source_key` describes the *format* (`"unknown_url"`, `"isrc"`), distinct from `external_type` which names the entity kind.
- **`FetchProvider: CanonicalizeProvider`** — `fetch_entry` returns an `EntityResult`; `resolve_external_source` lets a backend enrich an `ExternalSources` map with IDs in its own namespace (used for cross-provider linking, e.g. ISRC → Spotify).
- **`RawFetchProvider`** — used only by `update_fixtures` to capture raw JSON payloads.

`EntityResult` (`providers/types.rs`) holds release date, `ExternalSources` (`HashMap<source, HashSet<identifier>>`), `EntrySpecificData` (Track/Release/ReleaseGroup/Artist), aliases, and **child sources**.

#### Children are streams, not vectors

Children are exposed as `ChildSource<T>: Stream<Item = Result<(ChildRef, T), Error>>`. The trait extends `futures::Stream` so combinators (`buffer_unordered`, etc.) work directly. Three concrete impls in `types.rs`:

- `VecChildSource` — adapts a `Vec<ChildRef>`.
- `PaginatedChildSource` — lazily walks API pagination via a `PageFetcher`.
- `CachedChildSource` — read-through buffer over another source, allowing multiple cursors to replay/extend the same stream.

`ChildSource` also exposes `evaluate_expr(&CompiledMatcherExpr) -> Tribool` for **static analysis** of matcher expressions against pending items without consuming them — used by the matcher system for early-exit in quantifier checks.

#### Listing snapshots (`providers/listing.rs`)

Growing listings (YouTube uploads/playlists, artist discographies, playlist items) are built with `listing_source(store, ListingKey, ListingOrder, fetcher)`. With a `ListingStore` (only the `import` binary passes one, via `build_providers_with_listings`) the listing is cached as one snapshot of `ChildRef`s in the HTTP cache DB; without one it's a plain `PaginatedChildSource`. `import --refresh` refreshes snapshots once per run: `NewestFirst` (YouTube uploads) incrementally, stopping at the first page of known items; `Unordered` in full. Refresh pages skip every cache layer via the task-local `http::bypass_cache`. Updates are add-only, and the importer always gets a complete listing. YouTube refreshes are capped by `--quota-budget` against a per-day ledger (`http::quota::QuotaLedger`); leftover budget fully refreshes the oldest uploads snapshots (`full_refresh_pass`). Design: `docs/plan-update.md`.

#### Fetch-options DAG

`EntryFetchOptions` is a list of `ChildRule { matcher, options_id }`. Options live in a flat arena `EntryFetchOptionsPool` and reference each other by `OptionsId`, so rules can recurse (e.g. `main → main`) without `Arc` cycles. Entry 0 is the no-rules sentinel.

The human-facing format is YAML, parsed in `providers/fetch_options_yaml.rs`: a flat map of named option sets where `main` is the root and other keys are reusable. A two-pass deserializer pre-allocates slot IDs so named sets can reference themselves before their body is parsed (the `EntryFetchOptionsPool::patch` API exists for this). See `config/fetch_options/fetch_discography.yaml` for a worked example, including the `./other.yaml::name` cross-file reference syntax.

Matchers (`ChildMatcher` / `ChildMatcherExpr`) are config-shaped; before evaluation they're compiled to `CompiledChildMatcher` / `CompiledMatcherExpr` with regexes pre-compiled and `All`/`Any` arms sorted cheapest-first. Evaluation uses **Tribool** (True/False/Indeterminate) Kleene logic so matchers that depend on un-fetched entity data (duration, YouTube description) can still drive early-exit decisions.

### Backends (`src/providers/backends/`)

Each backend module mirrors the API entity it wraps (e.g. `musicbrainz/{artist,recording,release,release_group,url,isrc}.rs`). All nine backends — `youtube_api`, `spotify`, `musicbrainz`, `discogs`, `soundcloud`, `nicovideo`, `vocadb`, `anisongdb`, `local` — are wired into the registry (`vocadb` answers from a local copy: `docs/VOCADB.md`; so does `anisongdb`: `docs/ANISONGDB.md`); `ytdlp.rs` is a single-file helper used by SoundCloud/NicoVideo for stream URL resolution.

**MusicBrainz mirror.** `MusicBrainzConfig::mirror_db` points at a SQLite file produced by `mb_extract_urls` (initial bootstrap from an `mbdump.tar.bz2`) and kept fresh by `mb_sync_replication` (which calls into `src/replication.rs` to apply dbmirror v2 packets to the local `musicbrainz.url` table). When set, `lookup_url` skips the network round-trip for URLs the mirror doesn't know about — the common no-match case.

### Registry (`src/providers/registry.rs`)

`RegistryConfig` is the YAML config consumed by `build_providers(&config, http) -> Vec<Arc<dyn FetchProvider>>`. Backends are `Option<Config>`: omit → defaults (reads from env), `~` → disabled. `Credential` is either a literal string or `{ env: "VAR_NAME" }`. Backends with missing credentials are skipped with a warning, not an error.

`canonicalize(raw)` and `normalize(raw)` are top-level helpers that try every backend canonicalizer in priority order (see `all_canonicalize_providers()`); used by the importer to seed `(source_key, identifier)` pairs from arbitrary URLs.

### HTTP stack (`src/http/`)

`HttpClient::make_request(req, body_extractor)` is the single transport entry point. `BodyExtractor` decouples deserialization from transport (`bytes`/`text`/`json<T>`/`auto`).

`HttpClientConfig::build()` composes a layered client, innermost → outermost:

```
DefaultHttpClient → DomainScheduler → Coalescer (opt) → DB cache (opt) → Memory cache (opt) → Activity layer → Usage layer
```

Cache hits at an outer layer bypass scheduling and batching.

`http::usage` counts requests per job: a `Usage` set with `usage::scope` (carried into `Activity::spawn` tasks) is tagged on each request by the outermost layer, a coalesced batch carries every member's, and `QuotaCounter` charges YouTube units to each. The server's Jobs view reads it (`ingest_progress::JobProgressSink`).

`Coalescer` (`http/coalescer.rs`) merges single-entity requests matched by per-backend `CoalesceRule`s (YouTube `videos`/`channels`/`playlists.list`, Spotify tracks/albums/artists) into batched calls. Full batches fire immediately; partial batches fire only when `http::Activity` (`http/activity.rs`) reports the process idle, i.e. every piece of running work is parked in a coalescer queue. Traversal roots must be wrapped in `Activity::global().track(..)` (the pipeline does this) so CPU work between awaits isn't mistaken for idleness; tasks started with `Activity::spawn` are tracked too, including while queued for their first poll. `DomainScheduler` (`http/scheduler.rs`) enforces per-domain concurrency and a two-phase retry on 429 (and per-domain extra statuses like MusicBrainz's 503): phase 1 honours `Retry-After` for N attempts, phase 2 is exponential backoff. The special host key `"*"` is the default applied to unlisted domains. Host keys include the port (`localhost:5000`), so self-hosted services get their own cap; the import walk is parallel, so an uncapped one can be overloaded.

`HttpCache` (`src/httpcache/`) has two impls: `MemoryHttpCache` (in-process) and `DbHttpCache` (SQLite/SeaORM). `DbHttpCache` reads through a read-only pool and writes through one writer task that commits queued rows in batches (rows are served from a pending map until committed); binaries that write the cache call `httpcache::db::flush_all()` before exiting. A failed cache write is logged, never a failed request. Cache keys default to `"{METHOD}:{url}"` but can be overridden per-request via `Request::cache_key`.

### Import pipeline (`src/pipeline/`)

Shared by the `import` and `dedup` binaries. Modules:

- `importer.rs` — structured-concurrency traversal (see below).
- `state.rs` — in-memory `State` accumulator; `claim` prevents duplicate processing.
- `flush.rs` — persists `State` into SeaORM/SQLite.
- `dedup.rs` — barriers stored in the DB: loading, YAML import, and `regroup_entries`, which re-applies them to existing entries (replaying stored links, or a shallow re-import).
- `progress.rs` — wraps `HttpClient` in `indicatif` bars; routes `tracing` through `MultiProgressMakeWriter`.

#### Dedup barriers (`pipeline/dedup.rs`)

A barrier declares that two (or more) entities must never be merged into one DB entry even if the importer would normally unify them (e.g. two tracks sharing an ISRC). Barriers are stored in the DB (`barrier_group`/`barrier_member`, loaded per run by `DedupConfig::load`) and made from the player: an entry's **Unmerge…** panel draws its sources and identity links as a graph, and cutting lines splits it into parts, stored as a barrier with an anchor per part and applied at once, and lists the barriers touching the entry with an undo (`src/bin/server/unmerge.rs`). YAML barrier files are only read by `dedup --import-yaml`; `docs/CONFIG_REFERENCE.md` has their format.

An anchor's members are force-merged into one entry, and two pairs assigned to different anchors within the same group can never share an entry. List a pair that two anchors share as a member of the anchor it belongs to. A pair under anchors of two groups takes the later group's. The `dedup` binary re-applies violated barriers to an existing DB without ingesting new URLs.

### Importer (`src/pipeline/importer.rs`)

The importer is a structured-concurrency traversal that turns a starting URL into a populated `musiclib.db`. Identity throughout is the `Pair = (source_key, identifier)`. Per-pair operation:

1. Canonicalize via the first matching provider.
2. Record an `is_rel` edge from input pair → canonical pair if they differ.
3. **Claim** the canonical pair (`State::claim`); losing claimers exit early but the `is_rel` above is preserved.
4. `fetch_entry`.
5. Store `PairMetadata` (entry_type, release_date, extra, specific_data, aliases) on the canonical pair.
6. Fixed-point cross-link loop: ask every other provider to `resolve_external_source` until no new IDs are added. Providers that already own a namespace in `sources` are skipped. HTTP-layer caching makes repeated calls cheap.
7. Recurse into every other source in the result (linked via `is_rel`) and every child (linked via `has_rel`, primary child pair chosen from `flatten_pairs`, siblings linked via `is_rel`).
8. Await every subtask. Each runs as its own tokio task (`Activity::spawn`, abort-on-drop), so the walk uses every core while staying structured: no detached work, and cancelling the root cancels the tree.

`flush.rs` persists the collected `State` (metadata, `is_rel`, `has_rel`) into the SeaORM schema defined in `src/musicdb/mod.rs`. That schema is **pair-centric**: all metadata, aliases, child edges, and contributions are keyed by `(source, identifier)`; the `entry` table is just a grouping primitive whose `id` is referenced from `entry_source.entry_id`. A DB-level entry merge therefore only needs to re-point `entry_source` rows.

### Player and its two servers (`src/player/`)

`src/player/` is the player shared by both server binaries; `src/bin/server/` (the PC) and `src/bin/edge/` (an always-on copy on a VPS, for when the PC is off) add only their own routes. The edge serves a snapshot of the PC's library and never imports, curates or talks to NRS. A user edit (play, playlist, preference, profile) must go through `player::ops`, not straight to the DB: the edge applies it to its copy and records it in an outbox for the PC, and an edit that skips `ops` never reaches the PC. Design: `docs/plan-edge-server.md`. Deploy with `./deploy-edge`.

### Tests and fixtures

Each backend ships checked-in JSON fixtures next to its source (e.g. `youtube_api/channel_watame.json`). Tests use `test_utils::MockHttpClient` (`(Method, url) → Response` map) to replay these. `fixtures.yaml` is the manifest the `update_fixtures` binary uses to re-record from real APIs when an upstream schema changes.

## Notes

- Display groupings (soft identity + edition groups) are stored in `display_group`; triggers on `entry_relation`/`entry` queue changed entries in `display_group_dirty`, the server applies the queue every second, and reads fall back to the region walk while it's non-empty (`src/musicdb/display_groups.rs`, `docs/plan-read-model.md`). Artist pages and appearances read narrow per-entry facts from `src/musicdb/discography.rs`.
- Server jobs (`src/bin/server/jobs.rs`) carry a label/trigger/params, are recorded in `job_run` and streamed on `GET /api/jobs/events`; the player's Jobs mode shows running jobs and history (`docs/plan-jobs-ui.md`).
- The library update walks the update roots the player keeps (`update_root`, `/api/roots`), as `POST /api/update` or `import --update` (`pipeline::update`; `docs/CONFIG_REFERENCE.md`, "Library updates").
- The DB HTTP cache records TTLs but never expires entries on read; updates come from listing refreshes, not TTLs.
- `docs/BATCHING_PROVIDERS.md` is the original design doc for the coalescer; its firing rule section is superseded (see the status note at its top).
- `docs/CONFIG_REFERENCE.md` has full annotated examples for `providers.yaml`, `http.yaml`, fetch-options files, and the YAML barrier format.
- NRS is an optional extension of the player, never a dependency: everything that talks to the NRS app sits behind the `nrs` Cargo feature (`src/bin/server/nrs_pool.rs`, `nrs_bridge.rs`) and degrades to "unavailable" when NRS isn't running. The play log (`play_event`, `/api/plays`) and edition folding (`EditionProjection::rank_target`) are musiclib's own. See `docs/plan-listen-and-score.md`.
- `docs/DEV.md` covers dev environment setup (Nix and non-Nix paths).
- Learned soft-dedup lives in a separate repo, `nrs-org/learned-matcher` (checked out next to this one at `../learned-matcher`): the training pipeline, the `inference` cdylib (`libinference.so`), `rhai/match.learned.rhai`, the Jev refine step and the design docs (`plan-learned-matcher.md`, `plan-v15-runtime.md`, `plan-jev-in-script.md`). This repo keeps the host contract: the `ffi` module, the lazy `Entry` type, `pair_facts_json(...)` (`src/pipeline/pair_facts.rs`, `musiclib-pair-facts/1`; scripts get extra per-pair DB data from it, not from new `EntryInfo` fields), `relation_facts(a, b)` (provider cover/remix/arrangement graph over identity components; softmatch skips pairs an edition relation already links, and provider edition relations are cannot-link for soft identity), `defer`/`refine`, and `ctx.phase` (two passes, `docs/plan-two-pass-softmatch.md`: `"identity"` applies only MERGEs, then `"edition"` rescores nominated identity-cluster pairs on merged views and applies only RELATEs, without `refine`). Its pipeline reads and writes this repo's `data/`. Host tests for its scripts and cdylib skip when `../learned-matcher` (or `MUSICLIB_LEARNED_MATCHER`) is absent.

## Documentation layout

- `README.md` is the human-facing landing page; `guide/human/` holds the human/half-human docs (`1-architecture.md`, `2-legal.md`, `3-setup.md`), and `guide/ai/` holds the older AI-generated user guide (`architecture.md`, `concepts.md`, `configuration.md`, `usage.md`, `following-artists.md`, `recommendations.md`, `local-entries.md`, `edge-server.md`, `player.md`, `own-copies.md`, `web-app-and-discord.md`, `tutorial.md`). Write for someone who doesn't use NRS or this repo's dev stack; NRS-only features get their own labelled section (`usage.md#with-or-without-nrs`). Keep it plain and short; see the existing pages for the tone.
- `docs/` holds reference (`CONFIG_REFERENCE.md`, `DEV.md`), per-feature docs (`lastfm.md`, `radio.md`) and design plans (`plan-*.md`). Plans are not user docs; link to them sparingly from `guide/`.
