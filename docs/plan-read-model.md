# Plan: a read model for the player

Status: done 2026-10-27 (results and departures from the plan at the end).
Starts from the `/discography` slowness on artist pages (鹿乃, entry 5707).

## Problem

The player reads straight from the import tables. Those are keyed by
`(source, identifier)` pairs, which suits importing: a merge only re-points
`entry_source`. For reading, every request has to rebuild what it needs:

- pair → entry → type lookups, one query each, joined up in Rust;
- the identity and edition groupings, rebuilt from `entry_relation` by
  `display_projections_around` (18 callers outside tests);
- release kind, title folding and play totals, computed in Rust after
  loading, so SQL can't sort, filter or limit by them.

Measured on 鹿乃's `/discography` (release build, snapshot DB, SQL logging
off, ~165 ms per request):

| Step | Time | Rows read |
|---|---|---|
| Groupings (region query + build) | 46 ms | 6,586 relations; almost all about other singers' covers of the same songs |
| Tracklists (only to count tracks) | 32 ms | ~4k |
| Linked entries, release-group fold | 35 ms | ~3k |
| Sources, credits, titles | 44 ms | ~6k |

That's about 21k rows read to return 96 releases and 302 tracks. The page
first shows 32 of them: the top 5 tracks, 12 releases and 15 tracks, plus
counts.

The goal: per request, read about what the page shows. Graph work happens
when relations change, not when someone opens a page.

## What stays, what's added

The import tables stay the source of truth, unchanged. Added:

1. `display_group`: each entry's grouping results, kept up to date from
   `entry_relation` (Part 1).
2. Queries that join through the existing pair indexes instead of making
   round trips from Rust (Part 2). The pair → entry joins are fast in SQLite
   (`entry_source(source, identifier)` is unique-indexed, and `entry_child`
   and `contribution` are indexed on both pairs). The cost today is the
   round trips and decoding, not the joins, so no entry-keyed copy of
   `entry_child` or `contribution` is needed.

## Part 1: `display_group`

### Table

```sql
CREATE TABLE display_group (
  entry_id           INTEGER PRIMARY KEY,
  identity_canonical INTEGER NOT NULL,  -- SoftIdentityProjection::component_of
  edition_group      INTEGER NOT NULL,  -- EditionProjection::group_of(canonical)
  default_member     INTEGER NOT NULL,  -- EditionProjection::default_member_of
  rank_target        INTEGER NOT NULL,  -- EditionProjection::rank_target
  original           INTEGER,           -- EditionProjection::original_of
  parent             INTEGER            -- EditionProjection::parent_of
);
CREATE INDEX idx_display_group_identity ON display_group(identity_canonical);
CREATE INDEX idx_display_group_edition ON display_group(edition_group);
```

Only entries that some grouping relation touches get a row (~32k of 59k
today). A missing row means the entry groups only with itself, so reads use
`COALESCE(dg.x, e.id)`.

Edition edge labels ("instrumental", ...) and the `conflicts` lists stay out
of the table. The entry page's edition list reads the relations among one
group's members, a handful of rows.

### Keeping it current

**Triggers** on `entry_relation` (insert, delete, and updates of
`entry_a`/`entry_b`/`enabled`/`kind`/`extra`) and on `entry` (delete) add the
affected entry ids, old and new endpoints, to a queue table
`display_group_dirty(entry_id)`. The trigger's `WHEN` clause skips relation
kinds the groupings don't read. Triggers catch every writer without changes
to each one: the importer's flush, `merge_entries` (via `remap_relations`),
unmerge and regroup, softmatch apply, relate/dedup edits from the player,
`repair_multi_work`, the `import` CLI in its own process, and Python
backfills.

**Draining** (`MusicDb::refresh_display_groups`) takes the queued ids, runs
today's region query from all of them at once, builds both groupings with
the existing `build_soft_identity_projection` and `build_edition_projection`,
rewrites the rows of every entry in the region (deleting rows that are now
trivial or whose entry is gone), and clears the queue, all in one write
transaction.

This is exact for the same reason `display_projections_around` is exact
(its doc comment, and the test `local_display_projections_match_global`).
The region is closed under every kind either grouping reads. A deleted
relation queues both endpoints, and the regions grown from them after the
delete together cover the old component. Above a threshold (say 5k queued
ids, as after a softmatch apply), it rebuilds the whole table instead, from
`soft_identity_projection_for_display` and `edition_projection_for_display`.

**When it drains:**

- At the end of each importer flush and each softmatch apply, so a read
  rarely finds a queue.
- On read: before using the table, a read runs
  `SELECT EXISTS(SELECT 1 FROM display_group_dirty)` and drains if it finds
  anything. That covers writes from other processes, and keeps a merge or
  relate edit visible on the very next page load. The check costs
  microseconds. A drain is the incremental one above: milliseconds for a
  small edit, more if the edit touches the big cover cluster.

**Migration:** create the tables and triggers, then do a full build, gated on
`PRAGMA user_version` like the existing migrations.

### Tests

- After random relation inserts, deletes, toggles, merges and unmerges, the
  table equals the full rebuild from the global projections. This extends
  `local_display_projections_match_global`.
- A write through a second connection (standing in for the CLI) is visible
  to the next read.

## Part 2: `/discography` in SQL, paged

### Same meaning, new place

Rows mean exactly what they mean today (`discography.rs` module doc):

- **Linked entries:** the `entry_child` and `contribution` edges on the pairs
  of the artist's identity component (found through `identity_canonical`).
- **Release-group fold:** releases fold under a parent release group.
- **Rows:** grouped by `edition_group`. The row links to the group's default
  member if that is one of the candidates, else to the lowest candidate.
- **Plays:** summed over each row's identity components.

Each of these steps becomes a CTE joining through the pair indexes and
`display_group`. Nothing is decoded in Rust until the end.

- **Tracks:** fully in SQL. One aggregate query returns per row: rep id,
  `main`, roles, earliest date and plays. The top 5 are
  `ORDER BY plays DESC LIMIT 5`, the list is
  `ORDER BY release_date DESC LIMIT 15 OFFSET ?`, and the counts are
  `COUNT(*)` with a `FILTER` per chip.
- **Releases:** SQL computes one row per release group, with rep id, `main`,
  date, the primary and release types, and the track count (a `GROUP BY`
  over the tracklist edges, counting distinct track entries). Rust then
  computes the kind (`release_kind`) and runs `fold_by_title`, which needs
  the titles of the ~100 release reps. That's ~100 narrow rows, not ~3k
  decoded ones. Moving the title fold into SQL would need a stored
  normalized title, which aliases and display-name edits would have to keep
  current, so it's left out for now (see the open questions).
- **Detail only for what's shown:** titles, source kinds and `playable` for
  the ~32 visible rows, via `entry_titles_with` on those ids alone.

### API

```
GET /api/entries/{id}/discography
  → { counts: {albums, eps, singles, ..., tracks, plays, playable,
               release_filters: {All: n, ...}, track_filters: {...}},
      top_tracks: [5 rows], releases: [first 12], tracks: [first 15] }
GET /api/entries/{id}/discography/releases?filter=&offset=&limit=
GET /api/entries/{id}/discography/tracks?filter=&q=&offset=&limit=
GET /api/entries/{id}/discography/shuffle   → playable track ids + titles
```

The `releases` and `tracks` endpoints back **Show all**, the filter chips and
the track search box. Search matches on the trigram index
(`entry_alias_fts`) restricted to the artist's rows, so it finds aliases,
not only the shown title. **Shuffle** fetches its queue when clicked. The
"N playable tracks" hint needs a playable count up front. `embed_for` decides
playability per source in Rust, so it either becomes a `CASE` on `source`, or
the hint gets fetched with the shuffle list. That's decided while building
it.

### Frontend

`fillArtistPage` renders from `counts` and the first rows, and fetches on
**Show all**, a chip, search input (debounced) and **Shuffle**. The
"Loading discography…" placeholder from 2026-10-27 stays.

### Checking it

A test-only harness runs the old `discography()` and the new endpoints on
every artist in a copy of the real DB and compares the full lists (paged
through), the counts and the top 5. Expected differences:

- `release_kind` takes the first known primary type in whatever order the
  rows came back. SQL picks one in a fixed order, so a release whose sources
  disagree on the primary type can change kind. Each such difference gets
  listed.

### Target

鹿乃's first screen under 20 ms on the server (release build), from ~165 ms.

## Part 3: the other callers

Each one moves from `display_projections_around` to reading `display_group`
on its own, after Part 1. Most need only `identity_canonical`,
`edition_group` and `default_member` for a list of ids. A helper builds the
`SoftIdentityProjection` / `EditionProjection` they already use from table
rows plus the members of the groups involved. That loads the groups
themselves, not the region around them, which is much smaller near the big
cover cluster.

| Caller | Used for |
|---|---|
| `entries.rs` (entry page, summaries, search's `dedupe_by_edition`) | identity members, edition groups |
| `discography.rs::appearances` | same as `/discography` |
| `player.rs` (shuffle candidates, graph view, queue) | edition groups; the graph view also needs relations |
| `preferences.rs`, `cover.rs` | identity members |
| `nrs_bridge.rs`, `nrs_pool.rs` (`nrs` feature) | edition groups, `rank_target` |
| `musicdb/songs.rs`, `mod.rs` 4685/4719/4798 | edition groups for song edits |

The graph view (`player.rs:1159`) shows the relations themselves, so it keeps
reading them. It only needs the table to know which groups to draw.

## Not doing

- **An in-memory cache** in the server: the CLI writes from another process,
  and a cache needs its own staleness check. The table plus triggers covers
  every writer.
- **A stored discography per artist:** an artist's rows change whenever any
  of their releases, tracks, credits, relations or plays change, so the
  refresh trigger would be far harder than the table's. Revisit only if
  Part 2 misses its target.
- **Entry-keyed copies of `entry_child` / `contribution`:** the existing pair
  indexes make the joins cheap.

## Open questions

1. Drain on read, as proposed, or only at write time plus a background tick
   in the server? Drain-on-read is always fresh, but a read can wait behind
   the importer's write transaction.
2. Titles: keep `fold_by_title` in Rust over ~100 release rows, or store a
   normalized title per entry so releases can page fully in SQL too?
3. Order: Part 1 and `/discography` first, then `appearances` and the entry
   page, then the rest. Or move the whole of Part 3 in one go?

## Phases

1. `display_group` + triggers + drain + migration + tests. Measure the full
   rebuild and a typical drain.
2. `/discography` endpoints + frontend + comparison harness. Measure the
   first screen.
3. Other callers, one at a time, each measured before and after.

## Results (2026-10-27)

Release build, copy of the library, SQL logging off, median of 11:

| Request | Before | After |
|---|---|---|
| 鹿乃 `/discography` | ~165 ms, 74 KB | 37 ms, 6.7 KB |
| `/discography/releases`, `/tracks` page, `/shuffle` | — | 34–53 ms |
| `/appearances` (mean of 400 tracks) | 5.1 ms | 2.1 ms |
| Entry page of a track in the big cover cluster (37355) | ~195 ms | ~65 ms |
| Full `display_group` rebuild (migration) | — | 294 ms, 32,395 rows |

The comparison against the old code (308 artists: every release filter
paged through, every track, the counts and the top 5; 400 tracks'
appearances) matched except for two data cases:

- Entry 20287 holds two MusicBrainz releases (#24 and #25 of a radio
  show), each under its own release group. A release under two groups now
  folds under the lower id; before, under whichever row came back first.
  The entry is a wrong merge to undo by hand.
- Release 59139: Spotify says compilation, UPC says album. The kind comes
  from the first source in a fixed order now (expected, see Part 2).

### Departures from the plan

- **No `rank_target`/`original`/`parent` columns.** Nothing reads them from
  SQL. Callers that need them build projections from the group's
  relations.
- **Reads never apply the queue.** While `display_group_dirty` holds
  anything, reads use the region walk (`display_projections_region`): exact,
  and never waiting on SQLite's write lock behind an import. The server
  applies the queue every second (`main.rs`). Open question 1 is settled
  this way.
- **`MusicDb::display_groups`.** 鹿乃's seeds sit in edition groups of 4,467
  entries (the big cover cluster is one group), so building projections
  from a group's relations is as big as the old region for them. The
  discography, appearances and `component_members` (15 callers) read only
  component, group and default from the table instead, without relations.
- **`display_projections_around`** now builds from the relations inside the
  seeds' groups (exact, `incremental_refresh_matches_full_rebuild`). The
  write paths (`edit_song`, `set_edition_derivation`) keep the region walk.
- **Search** filters the resolved titles on the server, which is what the
  page did before. FTS over aliases would match names the row doesn't show.
- **Independent queries run at once** (`tokio::try_join!`). That helped less
  than expected: perf shows SQLite's page-cache and allocator mutexes, and
  most of the time is B-tree lookups on the `(source, identifier)` string
  keys, about 4 µs per joined row.

### Not done

- Covering indexes on `entry_source`, `contribution` and `entry_child` make
  these queries ~40% faster, but add 79 MB (+18%) and slow imports.
- The debug build compiles SQLite at `-O0` (`[profile.dev.package."*"]` sets
  no `opt-level`), likely a large part of the debug/release gap (~690 vs
  ~200 ms before this change; not measured separately).
