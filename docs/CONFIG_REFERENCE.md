# Configuration Reference

`musiclib-rs` uses two YAML config files, a family of fetch-options YAML files,
and a directory of dedup barrier files. The canonical examples live in `config/`.

---

## `providers.yaml`

Controls which API backends are enabled and what credentials they use.

### Credential values

Every credential field accepts either a literal string or an environment-variable reference:

```yaml
api_key: "my-literal-value"
api_key: { env: "MY_ENV_VAR" }
```

When the environment variable is unset the credential resolves to `None`. Backends
with missing required credentials are skipped with a warning, not a hard error.

### Disabling a backend

Set any top-level backend key to `~` (YAML null):

```yaml
discogs: ~       # disabled
nicovideo: ~
```

Omitting the key entirely uses the default config (credentials read from the
standard environment variables listed below).

### Backend reference

#### `youtube_api`

| Field | Type | Default env var | Notes |
|---|---|---|---|
| `api_key` | Credential | `YOUTUBE_API_KEY` | Required |
| `ytmusicapi_server_url` | Credential? | `YTMUSICAPI_SERVER_URL` | Optional; enables YouTube Music metadata enrichment |

#### `spotify`

| Field | Type | Default env var | Notes |
|---|---|---|---|
| `client_id` | Credential | `SPOTIFY_CLIENT_ID` | Required |
| `client_secret` | Credential | `SPOTIFY_CLIENT_SECRET` | Required |

#### `musicbrainz`

| Field | Type | Default env var | Notes |
|---|---|---|---|
| `token` | Credential? | `MUSICBRAINZ_TOKEN` | Optional; raises rate limit |
| `base_url` | Credential? | `MUSICBRAINZ_BASE_URL` | Defaults to `https://musicbrainz.org/ws/2` |
| `mirror_db` | Credential? | `MUSICBRAINZ_MIRROR_DB` | Path to local `mb_mirror.db`; auto-detected from the data dir if omitted |
| `dump_base_url` | Credential? | `MUSICBRAINZ_DUMP_BASE_URL` | Used by `mb_extract_urls` only; defaults to the public MetaBrainz server |
| `server_replication` | `{command: …}` or `{url: …}`? | — | How to read a self-hosted server's replication sequence; see below |

Recording imports look up each performed work with `artist-rels+work-rels`
to collect writing credits and group versions of the same song. These
lookups also run when `resolve_original_recordings: false`; that setting
only disables original-recording discovery. A missing work (404) is skipped,
while other work lookup failures fail the recording fetch rather than
silently discarding existing credits on re-import. See
[artist credits](ARTIST_CREDITS.md) for metadata and scope details.

If `mirror_db` is set (or found automatically), URL lookups skip the network for
URLs not in the mirror. Build the mirror with `mb_extract_urls` and keep it fresh
with `mb_sync_replication`.

**Mirror and self-hosted server.** The mirror must never be ahead of the
server it sends lookups to: it would vouch for URLs the server doesn't have
yet, and their 404s get cached. With a self-hosted `base_url`, set
`server_replication` so the tools can read the server's replication sequence:

```yaml
musicbrainz:
  base_url: http://localhost:5000/ws/2
  server_replication:
    # musicbrainz-docker: ask its database
    command: >-
      docker exec musicbrainz-docker-db-1 psql -U musicbrainz -d musicbrainz_db
      -tAc "select current_replication_sequence from replication_control"
    # lightweight-mb instead: JSON with `replication_sequence`
    # url: http://localhost:8080/healthz
```

The command prints the sequence; the URL serves JSON with a
`replication_sequence` field. With it, `mb_sync_replication` stops at the
server's sequence (`--until N` overrides), `mb_apply_replication` refuses a
packet past it, and `import` refuses to run while the mirror is ahead.
Without it, both sync tools refuse to run and `import` warns. The public
server needs none of this.

#### `discogs`

| Field | Type | Default env var | Notes |
|---|---|---|---|
| `user_token` | Credential? | `DISCOGS_USER_TOKEN` | Optional; raises rate limit from 25 to 60 req/min |
| `base_url` | Credential? | `DISCOGS_BASE_URL` | Defaults to `https://api.discogs.com`; set for a local `lightweight-discogs` mirror |

#### `vocadb`

VocaDB, UtaiteDB and TouhouDB, answered from a local copy
([details](VOCADB.md)).

| Field | Type | Default env var | Notes |
|---|---|---|---|
| `db` | Credential? | `VOCADB_MIRROR_DB` | Defaults to `<data_dir>/vocadb.db`; without the file the provider is not started |
| `resolve_original_recordings` | bool | — | Follow a cover or remix to its original version; defaults to `true` |

#### `soundcloud`

| Field | Type | Default env var | Notes |
|---|---|---|---|
| `server_url` | Credential | `YTDLP_SERVER_URL` | URL of a running yt-dlp HTTP server |

#### `nicovideo`

Same fields as `soundcloud`. Both backends share the same yt-dlp server; you can
point them at the same URL.

| Field | Type | Default env var |
|---|---|---|
| `server_url` | Credential | `YTDLP_SERVER_URL` |

#### `local`

Resolves `local://` URIs to YAML entry files on disk.

| Field | Type | Notes |
|---|---|---|
| `base_dir` | path? | Directory holding the namespaces; relative `local://` paths resolve against it too. Defaults to CWD. |

Every directory directly under `base_dir` (a symlink works) is a
**namespace**. `local://<ns>/<kind>/<id>` names the file
`<base_dir>/<ns>/<kind>s/<id>.yaml`, where `<kind>` is `artist`,
`release_group`, `release` or `track`: `local://ctbgd/track/kitto` is
`<base_dir>/ctbgd/tracks/kitto.yaml`. A file inside a namespace is always
stored under its namespaced URL, however it was referenced (by that URL, by
absolute path, or by a path relative to another entry file), so its identity
survives moving the files. Any other file is identified by its absolute path,
`local:///abs/path.yaml`.

While `server` is running, it discovers new YAML entries in the namespaces
and checks them and imported absolute local paths every second. It imports
new files and re-imports edits after their contents stay unchanged for a
second. This also works through namespace symlinks and with editors that replace files on
save. Local children and source references are followed recursively; remote
providers are not fetched by the reload. Aliases, links, and child relations
use the normal import replacement rules. Invalid or missing files leave the
last imported metadata in place; fixing the file resumes reloading. Startup
also refreshes existing entries, picking up edits made while the server was
stopped. New files outside a namespace still need an explicit first import.
`namespace.yaml` settings are already read fresh by each soft-dedup pass.

In an entry file, a child's `relation` (`cover`, `remix`, `arrangement`, ...)
marks it as the original the entry derives from; child URLs from other
providers are canonicalized, so they meet that provider's own entries.

A namespace may hold an optional `namespace.yaml` with settings for all its
entries:

| Field | Type | Notes |
|---|---|---|
| `soft_match` | bool | Default `true`. `false` keeps soft-dedup (`softmatch`, and the online pass after each ingest) from linking any of the namespace's entries: every candidate pair involving one is skipped. Use it when the entry files already author identity and originals. A file that fails to parse also excludes the namespace, with a warning. |

### `listings`

Overrides `import --refresh` per listing kind (see
[Library updates](#library-updates-import---refresh)). The only useful value
is `cached`, which never refreshes that kind:

```yaml
listings:
  youtube:playlist_items: cached   # playlists' items stay as first fetched
```

### Full example

See `config/providers.example.yaml`. A minimal providers file that reads
everything from environment variables is just `{}` (or an empty file).

---

## `http.yaml`

Controls the HTTP client stack: caching, per-domain scheduling, and retry
behaviour. The stack from innermost to outermost is:

```
DefaultHttpClient → DomainScheduler → DB cache (optional) → memory cache (optional)
```

Cache hits at an outer layer bypass all inner layers, including scheduling.

### Top-level fields

| Field | Type | Default | Notes |
|---|---|---|---|
| `memory_cache` | bool | `false` | Wrap the stack in an in-process memory cache (no TTL; lives for the duration of the process) |
| `db_cache` | object? | absent | Persistent SQLite cache; see below |
| `schedulers` | map | `{}` | Per-domain scheduler configs; see below |
| `coalescer_max_hold` | duration? | absent | Fire a partial batch once its oldest request has waited this long, even while other work is still running (e.g. `"30s"`). Absent = only fire partial batches when nothing else could add ids to them |

### `db_cache`

```yaml
db_cache:
  path: "sqlite:///path/to/http_cache.db"   # defaults to $CACHE_DIR/musiclib-rs/http_cache.db
  cache_policy:
    default_policy:
      status_rules: [...]
    domains:
      api.example.com:
        status_rules: [...]
```

| Field | Type | Notes |
|---|---|---|
| `path` | string | SQLite connection string. Defaults to `$CACHE_DIR/musiclib-rs/http_cache.db` |
| `cache_policy` | object | Controls which responses are stored and for how long |

#### Cache policy

A `cache_policy` has a `default_policy` applied to all hosts not listed in
`domains`, and an optional per-host override map. Set a domain's value to `~` to
disable caching for that host entirely.

Each policy is a list of `status_rules`. Rules are evaluated in order; the first
matching rule wins.

```yaml
cache_policy:
  default_policy:
    status_rules:
      - status: 200
        policy: { ttl: "7d", swr: "1d" }
      - status: 404
        policy:
          ttl: { initial: "1h", multiplier: 2.0, max: "7d" }
          swr: "0s"
  domains:
    www.googleapis.com:
      status_rules:
        - status: 200
          policy: { ttl: "1h", swr: "6h" }
```

**`status`** — which HTTP status codes the rule applies to. Accepts:
- An exact code: `200`, `404`
- A class string: `"2xx"`, `"3xx"`, `"4xx"`, `"5xx"`
- The string `"any"` to match every response

**`policy`** — how to cache a matching response. Omit (or set to `~`) to
*not* cache responses matching this status.

| Field | Type | Notes |
|---|---|---|
| `ttl` | duration or backoff | How long the response is fresh. See duration formats below. |
| `swr` | duration | Stale-while-revalidate window added on top of `ttl`. Serve the stale entry and refresh in background. `"0s"` disables SWR. |

**`ttl` as a backoff** — lets the cache TTL grow each time the same URL returns
an error, reducing hammering on persistently failing endpoints:

```yaml
ttl:
  initial: "1h"
  multiplier: 2.0
  max: "7d"
```

The effective TTL is `initial × multiplier^(consecutive_error_count)`, capped at `max`.

> **Note:** expiry is recorded but not yet enforced. Reads ignore `ttl` and
> `swr`, so a stored response is served until it is replaced. New uploads and
> releases are picked up by refreshing listings instead: see
> [Library updates](#library-updates-import---refresh).

#### Duration formats

Durations are strings: `"500ms"`, `"30s"`, `"5m"`, `"1h"`, `"7d"`.

### `schedulers`

A map from hostname to scheduler config. The special key `"*"` is the default
applied to any host not explicitly listed.

```yaml
schedulers:
  "*":
    max_concurrent: ~         # null = unlimited
    retry:
      retry_after_attempts: 5
      backoff_attempts: 3
      initial_backoff: "1s"
      backoff_multiplier: 2.0
      max_backoff: "1m"
    channel_capacity: 64

  musicbrainz.org:
    max_concurrent: 1
    retry:
      retry_after_attempts: 5
      backoff_attempts: 3
      initial_backoff: "1s"
      backoff_multiplier: 2.0
      max_backoff: "1m"
      rate_limit_statuses: [503]   # MB uses 503 instead of 429
```

#### `SchedulerConfig`

| Field | Type | Default | Notes |
|---|---|---|---|
| `max_concurrent` | int? | `~` (unlimited) | Maximum in-flight requests for this domain |
| `retry` | object? | see below | Retry-on-rate-limit config; set to `~` to disable retries |
| `min_interval` | duration? | `~` (no pacing) | Minimum time between the starts of two requests to this domain, retries included. For hosts that count rejected requests against their limit (Discogs: `"1050ms"`) |
| `channel_capacity` | int | `64` | Depth of the request queue for this domain |

#### `RetryConfig`

Retries use a two-phase strategy. Phase 1 honours the `Retry-After` response
header; if no header is present, or phase 1 is exhausted, phase 2 uses
exponential backoff. Every phase-2 retry waits its backoff first.

| Field | Type | Default | Notes |
|---|---|---|---|
| `retry_after_attempts` | int | `5` | Max retries that use `Retry-After` (phase 1) |
| `backoff_attempts` | int | `3` | Max additional retries with exponential backoff (phase 2) |
| `initial_backoff` | duration | `"1s"` | Starting backoff for phase 2 |
| `backoff_multiplier` | float | `2.0` | Multiplier applied per phase-2 attempt |
| `max_backoff` | duration | `"1m"` | Upper bound on phase-2 backoff |
| `rate_limit_statuses` | list\<int\> | `[]` | Extra status codes treated as rate-limit responses, in addition to 429 |

**Spotify quota.** Besides the track/album/artist lookups, import makes one
`api.spotify.com/v1/search?q=isrc:…` call per MusicBrainz track that has an
ISRC (the ISRC → Spotify bridge). Give `api.spotify.com` its own scheduler
entry with a small `max_concurrent` (the example uses 4) so a large
MusicBrainz import doesn't hit Spotify's rolling rate limit; 429s are retried
with `Retry-After` either way.

---

## Library updates (`import --refresh`)

Growing listings (a channel's uploads and playlists, playlist items, artist
discographies on Spotify, MusicBrainz, Discogs and YouTube Music) are cached as
one snapshot each, in the `db_cache` database. Updates only add: removed items
stay. Tracklists don't grow, so they stay on the per-page HTTP cache and are
never refreshed; that includes YouTube Music albums and singles, which YouTube
lists as `OLAK5uy_…` playlists. Design: `docs/plan-update.md`.

| Invocation | Listings |
|---|---|
| `import <url>` | served from snapshots; a missing one is built from the HTTP cache |
| `import --refresh <url>` | YouTube uploads refreshed incrementally (fetch until a page of known videos, usually 1–2 units per channel); everything else refetched in full |
| `import --refresh=full <url>` | everything refetched in full |

`--refresh=full` needs the `=`; a bare `--refresh` leaves the next argument
for the URL list.

**Quota budget.** `--quota-budget <units>` caps the YouTube units refreshes
may use today, counting every run's usage in a per-day ledger (Pacific time,
when YouTube resets the quota). Once spent, listings are served from their
snapshots. With `--refresh`, the rest of the budget then goes to full
refreshes of the uploads snapshots whose last full fetch is oldest, which
catches videos that appeared below the page an incremental refresh stopped
at. `--no-full-refresh-pass` skips that step. Manual runs normally pass no
budget.

**The update.** The library update walks the **update roots** the player
keeps (`/api/roots`: a URL plus a fetch-options preset each; design:
`docs/plan-update-roots.md`). It runs as a player job (`POST /api/update`) or
from cron with `import --update`:

1. It catches the MusicBrainz URL mirror up to the MusicBrainz server, never
   past it (`mb_sync_replication`'s code; needs `METABRAINZ_ACCESS_TOKEN`,
   without which the mirror is only checked not to be ahead). It refuses to
   go on if a self-hosted server is more than 36 packets (about 36 hours)
   behind the newest published one, its replication having likely stopped
   (`--mb-max-server-lag`).
2. It imports the roots, one run per preset, refreshing listings within the
   day's budget (`--quota-budget`, default 8000). A listing several roots
   reach is refreshed once. The walk is pruned: a pair an earlier run
   fetched is skipped (it would come back from the HTTP cache unchanged),
   except roots, artists and playlists, whose listings may have grown. A
   preset is walked in full instead when one of its roots never was, its
   fetch options changed since, or its last full walk is a week old; a full
   walk also picks up new MusicBrainz links on known pairs and listings
   below them. `--full` (or `"full": true` on `POST /api/update`) walks
   everything in full.
3. It spends the rest of the budget on the full-refresh pass.
4. Each root's row records the outcome. A root that fails doesn't stop the
   others; `import --update` then exits non-zero.

```cron
0 6 * * *  cd ~/dev/nrs-org/musiclib-rs && nix develop -c cargo run --release --bin import -- --update >> ~/.cache/musiclib-rs/update.log 2>&1
```

To pick up a release right away, refresh just that root:
`import --refresh 'https://www.youtube.com/channel/…' --fetch-options vtuber_fetch_discography.yaml`,
or ingest it in the player with `"refresh": true`. A player ingest otherwise
serves listings from their snapshots.

---

## Fetch-options YAML

Fetch-options files control which **child entries** are fetched when importing a
parent entry, and with what options. The `import` binary takes a
`--fetch-options` argument pointing at one of these files.

Rules decide which children are **fetched**, not which are **recorded**:

- Fetching a non-artist entity (a release, release group or track) always
  records all of its children: an album's full tracklist, a track's credits
  and album. Children the rules don't fetch are stored as **stubs**: the pair,
  plus the type, name and duration the parent's listing gave it, with
  `entry_source.fetched_at` NULL. A later fetch fills the stub in.
- An artist's children are its discography, which is opt-in: only children
  the rules fetch are recorded.

An entity reached under several option sets in one run (say, an album reached
as a leaf from a track and with `main` from its artist) is processed under
each of them, so the result doesn't depend on which path arrives first.

The samples in `config/fetch_options/` define these presets.

| Title | File | Purpose |
|---|---|---|
| Artist discography | `fetch_discography.yaml` | Releases and tracks across providers, including YouTube Music albums and singles |
| Artist discography + YouTube uploads | `fetch_discography_with_youtube.yaml` | The artist discography plus long-form YouTube uploads filtered by title and duration |
| VTuber discography | `vtuber_fetch_discography.yaml` | Releases and selected music playlists from a channel |
| Utaite discography | `utaite_fetch_discography.yaml` | Releases plus filtered channel uploads, skipping YouTube playlists |
| Entry only | `no_fetch_discography.yaml` | Fetch the entry itself and record structural children as stubs |

Copy the sample files into `<config_dir>/fetch_options/` for the player. Keep
any files they reference alongside them.

A YouTube channel's discography lists its playlists and its long-form uploads
(the channel's Videos tab, playlist `UULF…`): Shorts and live-stream archives
are not listed.

### File structure

A fetch-options file is a flat YAML map of **named option sets**. The reserved
key `main` is the default starting point. Other named sets can also be selected
or referenced by a rule. Sets may reference themselves for recursive traversal.

Give any named set a `title` to control its label in Import and Update Roots.
Set `hidden: true` on helper sets to omit them from the picker. Other rules and
existing roots can still use those sets. A saved root stores the filename stem
and set name, so you can change its display title while keeping those IDs.
Untitled sets use the filename and, for a set other than `main`, its name.

```yaml
main:
  title: Artist discography
  child_rules:
    - match: { entry_type: artist }
      fetch: no_children          # reference a named set
    - match: { not: { entry_type: artist } }
      fetch: main                 # recurse

no_children:
  hidden: true
  child_rules: []
```

### Cross-file references

A `fetch:` value may reference a named set from another file using the syntax
`./path/to/other.yaml::name`:

```yaml
- match: { entry_type: artist }
  fetch: ./no_fetch_discography.yaml::main
```

The path is resolved relative to the file containing the reference.

### Child rules

Each element of `child_rules` is a `{ match, fetch }` pair. Rules are evaluated
in order; the first match wins.

| Field | Notes |
|---|---|
| `match` | A matcher expression (see below) |
| `fetch` | Named set, cross-file ref, or `null` to not fetch the child (a non-artist parent still records it as a stub; an artist parent drops it). Omitting `fetch` uses the default (no child rules). |

### Matcher expressions

#### Leaf matchers

| Syntax | When it matches |
|---|---|
| `always` | Every child |
| `{ entry_type: <type> }` | `track`, `release`, `release_group`, or `artist` |
| `{ external_type: "youtube:video" }` | Exact `source:entity` type string (e.g. `"spotify:track"`, `"musicbrainz:recording"`) |
| `{ name_regex: "pattern" }` | Entry name matches the regex (requires fetching the entry) |
| `{ url_regex: "pattern" }` | One of the child's URLs (source identifiers) matches the regex, e.g. `"[?&]list=OLAK5uy_"` for YouTube Music albums and singles. Never needs a fetch |
| `{ has_source: spotify }` | Entry has at least one identifier in the `spotify` source namespace |
| `{ appears_on: true }` | In an artist's discography: a release the artist only appears on (Spotify `appears_on`, Discogs `Appearance`/`TrackAppearance`), e.g. a various-artists compilation |
| `{ credit_role: "pattern" }` | One of the child's credits on its parent has a role matching the regex (provider role strings: MusicBrainz `listed_artist`, `vocal`, `composer`, …; Discogs free text such as `Vocals, Producer`). False for a child with no credits. Never needs a fetch |
| `{ duration_range: { min: 60000, max: 1200000 } }` | Duration in milliseconds; both `min` and `max` are optional |
| `{ index_range: { min: 0, max: 50 } }` | Child's position in the parent's child list; both optional |

#### YouTube-specific matchers

These require fetching the YouTube entry and therefore have higher cost.

| Syntax | When it matches |
|---|---|
| `{ youtube: { description_regex: "pattern" } }` | YouTube video description matches the regex |
| `{ youtube: { category_id: "10" } }` | YouTube video category ID (e.g. `"10"` = Music) |

#### MusicBrainz-specific matchers

| Syntax | When it matches |
|---|---|
| `{ musicbrainz: { release_group_primary_type: "Album" } }` | Release-group primary type: `"Album"`, `"Single"`, `"EP"`, `"Broadcast"`, `"Other"` |
| `{ musicbrainz: { release_group_has_secondary_type: "Live" } }` | Release-group secondary types contain the value: `"Live"`, `"Compilation"`, `"Remix"`, etc. |
| `{ musicbrainz: { release_status: "Official" } }` | Release status: `"Official"`, `"Promotional"`, `"Bootleg"`, `"Pseudo-Release"` |
| `{ musicbrainz: { release_country: "JP" } }` | Release country (ISO 3166-1 alpha-2) |
| `{ musicbrainz: recording_is_video }` | MusicBrainz recording has `video: true` |

#### Logical combinators

```yaml
match: { not: <expr> }

match:
  all:
    - { entry_type: track }
    - { duration_range: { min: 60000 } }

match:
  any:
    - { entry_type: track }
    - { entry_type: release }
```

#### Quantifier matcher

Matches a parent entry based on properties of its children. Requires fetching
children, so it is expensive.

```yaml
match:
  children_satisfy:
    matcher: { name_regex: "MV" }
    mode:
      ratio: { min: 0.75 }          # at least 75% of children match

# or using a count:
    mode:
      count: { min: 1, max: 100 }   # between 1 and 100 children match
```

Both `min` and `max` are optional in `ratio` and `count`.

---

## Dedup barriers

Dedup barriers prevent distinct real-world entities from being merged into a
single DB entry when they share ambiguous identifiers (e.g. a URL that redirects
to multiple artists, or a Wikipedia page shared between a group and a solo act).

### Where they live

Barriers are stored in the music DB (`barrier_group`, `barrier_member`). Make
one from the player: open an entry, **Unmerge…**, tick the sources that belong
to something else and split them off. The panel lists the barriers touching the
entry with an undo, and `dedup --list` prints them all.

Barriers used to be YAML files in `$CONFIG_DIR/musiclib-rs/dedup_barriers/`.
Nothing reads that directory any more; store such files with
`dedup --import-yaml <file|dir>...` (importing a file twice adds nothing). The
format below is that of those files.

### YAML structure

A barrier file is a list of **groups**. Each group contains two or more named
**anchors** — the distinct entities that must never be merged. Each anchor
declares all the pairs it owns under `members`.

```yaml
groups:
  - name: honeyworks-chico          # human label, used in logs only
    anchors:
      honeyworks:
        members:
          - musicbrainz:https://musicbrainz.org/artist/1dc670f7-...
          - unknown_url:http://www.honeyworks.jp/
          - unknown_url:https://ja.wikipedia.org/wiki/HoneyWorks
      chico:
        members:
          - musicbrainz:https://musicbrainz.org/artist/dbd0f795-...
          - unknown_url:http://www.chicoxxx.com/
```

### Fields

#### `groups[]`

| Field | Type | Notes |
|---|---|---|
| `name` | string | Optional human label, shown in log output |
| `anchors` | map\<string, Anchor\> | Two or more named anchors that define the barrier |

A barrier group with only one anchor is a no-op (there is nothing to separate).
In practice you will always have at least two anchors per group.

#### `Anchor`

| Field | Type | Notes |
|---|---|---|
| `members` | list\<pair\> | All pairs that belong to this anchor. Two effects: (1) positive — all listed pairs are force-merged together even if no URL cross-linking connects them; (2) negative — no listed pair may share a DB entry with a pair from a sibling anchor in the same group. |

#### Pair format

Every pair is a `source:identifier` string split on the **first** colon. Because
identifiers are often URLs (which contain colons), everything after the first
colon is kept verbatim:

```
musicbrainz:https://musicbrainz.org/artist/1dc670f7-1a43-4a71-973a-2ad181f4edd4
unknown_url:https://ja.wikipedia.org/wiki/HoneyWorks
spotify:https://open.spotify.com/artist/4Z8W4fKeB5YxbusRsdQVPb
```

All pairs are canonicalized through the provider registry before comparison, so
`unknown_url:https://youtu.be/dQw4w9WgXcQ` and
`unknown_url:https://www.youtube.com/watch?v=dQw4w9WgXcQ` resolve to the same
canonical pair.

### How the dedup barrier works

Every import flushes under all stored barriers: pairs of different anchors in
one group are kept in separate entries, and an anchor's pairs are merged. An
entry a flush touches that holds a barrier pair joins the flush whole, so a
merge can't carry an anchor pair the barrier never saw.

A barrier made or undone in the player is applied at once by regrouping the
entries it touches (`pipeline::dedup::regroup_entries`): with the DB's links
complete it replays their stored identity links, fetching nothing; otherwise
it re-imports their pairs shallowly from the HTTP cache. `dedup` (and
`import`, before importing) regroups the entries of any barrier the DB
violates.

### When to add a barrier

Add a barrier group when two or more real-world entities share an identifier that
causes the importer to merge them. Typical cases:

- A shared website or Wikipedia article (e.g. a group and its lead vocalist).
- A URL that redirects differently depending on context.
- Two MusicBrainz artists that share a Discogs or SoundCloud page.

The `members` list should contain the most authoritative, unambiguous pairs for
each entity (MusicBrainz URLs are ideal), followed by any ambiguous pairs you
want attributed exclusively to that anchor. All pairs in `members` are treated
identically: they are force-merged together and kept apart from sibling anchors.

---

## `match.rhai` — soft-dedup match script

The `softmatch` binary evaluates candidate entry pairs using a
[Rhai](https://rhai.rs/) script. Copy `config/match.example.rhai` to
`<config_dir>/match.rhai` and tune thresholds as needed.

Every verdict is soft: a MERGE asserts `same_identity`, never a destructive
merge (see below). The learned pair matcher's script, `rhai/match.learned.rhai`,
lives in the [learned-matcher](https://github.com/nrs-org/learned-matcher) repo with its cdylib.

Soft identity uses enabled `entry_relation` rows with kinds `same_identity` and
`different_identity`. The former creates virtual connected components; the
latter is a cannot-link barrier and wins over a conflicting same-identity path.
Corrections tombstone relation state and append to `dedup_feedback`.

### Lifecycle

The host calls these entry points in order; all but `decide` are optional:

| Function | Signature | Called when |
|---|---|---|
| `init` | `fn init() -> Dynamic` | Once after the script is loaded |
| `prepare` | `fn prepare(ctx, entries) -> array` | In batches of 512 entries before scoring; each returned value is that entry's `a.prepared` |
| `decide` | `fn decide(ctx, a, b) -> verdict` | For each candidate pair, on every core at once |
| `refine` | `fn refine(ctx, items) -> array` | After `decide`, in chunks of 256 non-DISTINCT pairs |
| `destroy` | `fn destroy(ctx)` | Once when the engine shuts down |

`refine` is where slow work belongs (network calls): `decide` runs in parallel
and must stay CPU-bound. Each item is `#{a, b, verdict}` (`verdict` is
`decide`'s map, with any extra keys `decide` attached); return one verdict per
item, `item.verdict` or `()` to keep it. A chunk that errors keeps its
verdicts.

There is no host CSV output: a script that wants one writes it through a
shared file handle (below). learned-matcher's `match.learned.rhai` does, when
`MUSICLIB_MATCH_CSV=<path>` is set: one row per scored pair with its final
verdict and the model's outputs, written from `decide` for DISTINCT pairs and
from `refine` for the rest, quoted by its `csv.rhai` module.

`init()` returns an arbitrary **context object** (`ctx`). The host holds it for
the whole run and passes it back as the first argument of every other hook. Use
it to carry state that must persist across calls — e.g. an FFI library handle,
a pre-compiled regex, or cached config values. Returns `()` when absent.

Rhai function scopes are completely isolated (no top-level `let`/`const`/`global::`
is visible inside a function), so the context object is the only supported way
to share state between calls.

### Entity fields (`a`, `b`)

`a` and `b` are `Entry` values (`type_of(a) == "Entry"`): fields are converted
to Rhai values only when the script reads them, as `a.durations` or
`a["durations"]`. Data beyond these fields comes from `pair_facts_json` (below),
not from new entry fields.

| Field | Type | Notes |
|---|---|---|
| `entry_type` | string | `"track"` \| `"release"` \| `"release_group"` \| `"artist"` |
| `entry_id` | int | Opaque DB entry ID; used with `semantic_sim` |
| `title` | string | Best known name (raw, unprocessed) |
| `durations` | array of int | Every distinct per-source duration (ms) |
| `release_dates` / `release_types` / `primary_types` | array of strings | Distinct per-source values |
| `pairs` | array of `#{source, identifier}` | Canonical DB pairs |
| `aliases` | array of strings | All known names (case-deduplicated) |
| `sourced_aliases` | array of `#{source, name}` | Authoritative sources first (non-video before video) |
| `peer_ids` | array of int | For tracks: credited-artist entry IDs. For artists: credited-track entry IDs |
| `track_positions` | array of `#{release_id, disc_no, track_no}` | Placement in releases; `disc_no`/`track_no` are `()` when unknown |
| `child_ids` | array of int | For releases: child track entry IDs used by bounded tracklist retrieval |

### Host-provided functions

#### String similarity

| Function | Returns | Notes |
|---|---|---|
| `normalize(s)` | string | Lowercase, alphanumeric+CJK only, whitespace collapsed |
| `jaccard(a, b)` | f64 | Token Jaccard on normalized strings |
| `levenshtein(a, b)` | f64 | Normalized Levenshtein |
| `jaro_winkler(a, b)` | f64 | Jaro-Winkler |
| `str_sim(a, b)` | f64 | `max(levenshtein, jaccard)` |

#### Regex

| Function | Returns | Notes |
|---|---|---|
| `compile_re(pattern)` | Regex | Pre-compile a pattern; store in `ctx` |
| `re_is_match(re_or_pat, text)` | bool | |
| `re_replace_all(re_or_pat, repl, text)` | string | `repl` is literal — `$` is not special |
| `re_captures_all(re_or_pat, text)` | `[[string]]` | Each inner array: `[full_match, group1, …]`; unmatched groups are `""` |

Both `re_*` functions accept either a pre-compiled `Regex` or a pattern `String`.

#### Verdict constructors

```rhai
merge(conf, reason)             // conf: f64 confidence in [0,1] -- soft: asserts same_identity, never destructively merges
relate(kind, conf, reason)      // kind: see below
relate(kind, conf, reason, metadata)  // + dedup-v2 metadata, e.g. #{transformation, derived_side: "a"|"b"}
defer(conf, reason)             // undecided: counted as DEFER; refine() can settle it
distinct()
```

A verdict map may also carry `origin` (default `"heuristic"`) and
`model_version`, recorded on the `dedup_feedback` / `entry_relation` rows it
writes — e.g. `v.origin = "jev"` for a verdict an external model made.

Valid `relate` kinds: `alt_version`, `live`, `remix`, `instrumental`, `cover`,
`medley`, `release_variant`, `in_release_group`, `same_artist`.

#### Pair facts

```rhai
pair_facts_json(source, identifier)        // → JSON string: one musiclib-pair-facts/1 object
pair_facts_json([[source, identifier], …]) // → JSON string: array of them (#{source, identifier} also accepted)
```

Per-pair data read lazily from the DB: names, durations, release date/types,
contributions (with artist entry id and best name), parent and child links
(with names), credited items (`credited` ids, `credited_names` alongside).
Keyed by `(source, identifier)`, so facts stay valid when entries merge.
Returns `()` when the run has no file-backed DB. Field list and ordering:
learned-matcher's `docs/plan-v15-runtime.md` §2b (`parents[].name` and
`credited_names` are later additions). learned-matcher's `match.learned.rhai`
uses it to feed the learned matcher, and its `jev.rhai` to build Jev's
evidence view.

#### Misc

```rhai
env_var(name)     // → string ("" when unset)
cache_dir()       // → <cache_dir> (app_dirs::cache_dir), for script-owned caches
url_decode(s)     // → percent-decoded string (input unchanged if not valid UTF-8)
read_text(path)   // → contents of a text file, path relative to the script's directory
to_json(v) / parse_json(s)
```

#### Files

```rhai
let f = file_create(path);   // truncate; or file_append(path). Paths relative to the CWD
f.write(s);                  // f.write_line(s) adds "\n"
f.flush();                   // also flushed when the run ends
```

A `File` is shared, not copied: keep it in `ctx` (opened once in `init`) and
write from any hook, including `decide` on every scoring thread at once. Each
call writes its whole string under one lock, so lines never interleave.

`print(...)` and `debug(...)` go to the log (`info` / `debug` level), not stdout.

#### Semantic similarity

```rhai
semantic_sim(a.entry_id, b.entry_id)  // → f64 cosine similarity [0,1]; 0.0 if either entry lacks an embedding
```

Returns the pre-computed value from the embedding cache — no HTTP call at scoring time.

#### Feature detection

```rhai
ffi_available()   // → bool: true when musiclib was built with --features ffi
```

### Semantic embedding hooks

If the script defines `embed_batch(ctx, texts) -> array-of-arrays`, the host
calls it in chunks of 512 at startup to embed every entry with a missing or stale
vector. Falls back to `embed(ctx, text) -> array` if `embed_batch` is not defined.
Vectors are stored in the sqlite-vec embedding cache
(`<data_dir>/embeddings.db`). A full run computes exact per-type top-k
neighbours in memory (tiled brute force, all cores) for candidate KNN;
SQLite is only the durable store of the vectors.

Two optional hooks control what is cached:

- `embed_text(ctx, entry) -> string` — the text an entry is embedded from
  (default: its best title; `()` skips the entry). An entry is re-embedded when
  this text changes. `match.learned.rhai` returns `title [A] primary artist` for
  tracks, the title encoder's training input.
- `embedding_model_id(ctx) -> string` — names the model (default `""`). The
  cache records it; when it changes, a full `softmatch` run drops every cached
  vector and re-embeds, so two scripts can share one `--embed-db` without mixing
  vector spaces. An import-time (focused) run seeing a different id skips
  semantic blocking instead of rebuilding the whole cache.

The embedding dimension must match the `--embed-dim` flag (default `256`).

### FFI module (`ffi::`) and the `inference` cdylib

When musiclib is built with `--features ffi`, the `ffi` Rhai module is available.
It lets the script bind and call functions in any C-ABI shared library:

```rhai
let lib = ffi::open("./libinference.so");   // path relative to the script file
let f   = lib.func("my_fn", "i32", ["ptr", "u64"]);
let rc  = f.invoke([some_ptr, 42]);
```

Supported types: `"void"`, `"i32"`, `"u32"`, `"i64"`, `"u64"`, `"f32"`, `"f64"`,
`"ptr"`, `"str"`.

Most calls need no `malloc`/`free`:

```rhai
let free_str = lib.func("inference_free_string", "void", ["ptr"]);
let text = lib.func("make_text", "str", ["ptr", "str"]).freed_by(free_str);
let s = text.invoke([h, "input"]);   // string args live for the call; () on NULL
let out = ffi::buf(8 * n);           // zeroed; freed when `out` leaves scope (or on throw)
lib.func("fill", "i32", ["ptr"]).invoke([out]);
let xs = ffi::read_i64(out, n);      // bounds-checked against the buf
let argv = ffi::cstr_array(texts);   // NULL-terminated char*[] in one buf
```

A `str` return is copied into a Rhai string; `.freed_by(free_fn)` releases a
caller-owned one after the copy. Read/write helpers take a `ptr` or a `buf`:
`ffi::read_cstr(p)`, `ffi::read_i64(p, n)`, `ffi::read_f32(p, n)`,
`ffi::read_f64(p, n)`, `ffi::read_ptr(p, i)`, `ffi::write_ptr(p, i, v)`, and
`ffi::write_*`. Manual `ffi::malloc(n)`, `ffi::cstr(s)` and `ffi::free(p)`
remain for memory a C API takes ownership of.

Relative paths (containing a `/` or `\`) are resolved relative to the **script
file**, not the process working directory.

#### The learned matcher (`libinference.so`)

The learned pair matcher, its `inference` cdylib (matcher, TypeSafe client,
optional Vulkan title encoder), `match.learned.rhai` and the Jev refine step
(`jev.rhai`, `jev/*.json`; on when `TYPESAFE_API_KEY` is set) live in the
[learned-matcher](https://github.com/nrs-org/learned-matcher) repo; its README covers building and installing them into
`<config_dir>`. musiclib-rs provides the host side: this `ffi` module,
`pair_facts_json`, the lazy `Entry` type and the `decide`/`refine` hooks.

The library handle is opened once in `init()` and held for the whole run via the
context object, so the model loads only once regardless of how many embedding
batches are processed.

The `ffi` feature adds a build-time dependency on `libffi` (compiled from source
via autotools); all other features are off by default.

### Vector search

Vector retrieval searches every same-type cached vector, for the current focus
entries only. Bulk searches use the installed `libinference` Vulkan helper when
available, with FP16 vector storage and FP32 reranking of an oversampled shortlist.
The helper requires a build with `--features vulkan` and vector-search ABI v1.
Older helper libraries and systems without a usable discrete GPU automatically
use batched CPU matrix multiplication. Small searches use the CPU directly.

Set `MUSICLIB_VECTOR_DEVICE=cpu` to force the CPU path, or leave it unset for
automatic selection. Set `MUSICLIB_VECTOR_FP16=false` to use FP32 GPU storage and
matrix multiplication. Final distances use the original FP32 vectors in both GPU
modes; FP16 retrieval can change close candidates through rounding.

The benchmark measures the complete retrieval step and records neighbors for
accuracy comparisons:

```sh
cargo run --release --example benchmark_vector_search -- <embedding-db-copy> <query-ids.txt> <neighbors.bin>
```

Use a database copy: opening an embedding cache checks its schema. Query IDs are
one per line.
