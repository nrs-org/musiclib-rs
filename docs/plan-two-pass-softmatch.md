# Plan: two-pass softmatch (identity first, then editions)

Status: implemented (2026-11-16), all in `score_candidates`
(`src/pipeline/softmatch.rs`).
- The one-parent rule (`EditionParents`, 2026-11-15) and its migration
  (`repair_edition_parents`, see "Migration of the live DB").
- Jev per identity cluster pair (2026-11-15): `refine_verdicts` applies the
  run's merges first, then sends DEFER pairs strongest first, a chunk at a
  time, skipping a pair already inside one identity (merges from earlier
  chunks included) or between two clusters already asked about. It asks a
  member pair, not a merged view.
- Pass 1 applies only MERGE verdicts. A RELATE or DEFER on an entry pair
  nominates its two clusters; pass 2 rescores each nominated cluster pair
  once on merged views (`merged_view`), under `ctx.phase = "edition"`, and
  never calls `refine`, so Jev is not asked twice. Pairs inside one
  identity, already related, rejected, or already one song (or blocked) are
  not rescored.
- A RELATE that `refine` gave a member pair (origin other than
  `heuristic`: Jev's) stands for its cluster pair when the merged views give
  none.
- A merged view's RELATE takes its direction and kind from the cluster
  pair's strongest member pair, rescored in the edition phase; without a
  member RELATE it keeps no direction. On merged views the direction head
  called the larger cluster (usually the original) derived, and the
  one-parent rule then refused the edge: in the first replay (1a's input,
  Jev off) 526 of the 951 song joins one pass made and two passes lost were
  RELATE on the view refused this way. The loss grew with cluster size (4%
  for single entries, 45% at 11–40 members). The member-pair direction
  recovered only 41 of them: most refusals hit a parent slot an earlier,
  stronger edge of the same run had taken.
- A cluster pair gets one attempt, so a taken slot loses the join, where
  one pass retried through other member pairs. Letting the free side take
  the slot instead was tried and dropped (2026-11-16 replay of 1a's input,
  Jev off): relations 3,843 → 4,551, but the joins it added shared a title
  less often than average, and songs fused again (Ado's 唱 + いばら + 金木犀
  + 阿修羅ちゃん into one 88-cluster group; generic "Opening" tracks into
  51). Strict two-pass writes about 14% fewer relations than one pass, with
  largest groups 48, 44, 42 against one pass's 50, 46, 46.
- The version-marker tier: `marked_side` (title words after the matcher's
  `MARKER_PATTERNS`, minus MV/full/remaster/"ver.") between the
  known-original tier and the release date. `repair_edition_parents` uses it
  too.
- Merged views: the embedding vector isn't needed (pass 2 retrieves no
  candidates). `relation_facts` sees the cluster's canonical id, so for a
  cluster this run merged it reports the facts of that one stored component.

## Problem

Softmatch scores entry pairs, and each pair gets one verdict: merge, relate,
defer, or distinct (`score_candidates`, `src/pipeline/softmatch.rs`). Learned
`derived_from` edges are then grouped by `build_edition_projection` into songs
(edition groups) with a union-find.

Two things go wrong:

- **Percolation.** A song is a connected component, so one wrong edge between
  two songs fuses them. With 34k learned edges, even 99% pair precision leaves
  hundreds of wrong bridges, and the bridges chain together. On 2026-11-05 the
  largest group reached 30.5k entries before manual cuts brought it down
  (`giant-edition-component` notes). Better pair accuracy alone can't fix this.
- **Wasted work.** A song with N versions needs N−1 edges. Entry-pair scoring
  proposes one edge per similar pair, close to O(N²). `score_candidates`
  already applies merges first and skips an edition edge whose two sides are
  already one song (`songs.same`). Even so, 8.2k of the 34.6k stored learned
  rows are redundant inside their song.

The read side already works in two passes: `display_group` resolves
`identity_canonical`, then `edition_group` over it. Only the writer mixes the
two passes together.

## Idea

1. **Identity pass.** Apply learned merges first, then rebuild the soft
   identity projection. Every later decision is about identity clusters, not
   entries.
2. **Edition pass over clusters.** Each identity cluster becomes one merged
   entry (in memory only; the DB stays soft-merged), and edition candidates
   are scored cluster against cluster. Identity doesn't change during this
   pass, so the merged views are stable. Apply relates strongest first,
   under one rule:

   > Each identity cluster has at most one parent: the cluster it derives
   > from (a cover's parent is its original). A cluster known to be an
   > original has none.

   Provider and manual edges are trusted. They are loaded first, may give a
   cluster several parents, and fill its parent slot.

Learned edges then form a forest: each song is a tree, and learned edges per
song are clusters − 1, which is O(N). The rule only asks about the cluster
itself, never about the shape of the songs around it, so it doesn't depend on
the order in which entries were imported: two covers imported before their
original each take the original as parent when it arrives.

The bound: a wrong parent moves the child's subtree into the wrong song. Two
songs can only fuse through a root taking a parent, and each root does that
at most once. Known originals never take one.

### Measured (2026-11-06)

Simulation over stored rows: identity from enabled `same_identity` rows,
provider + manual edition edges first, learned (`heuristic`/`jev`) edges by
confidence, descending. Sizes are in identity clusters. On
`musiclib.db.pre-megacluster-cut-20261105` (before the 600 manual cuts):

| | learned edges kept | largest groups | groups ≥ 50 |
|---|---|---|---|
| today's rule (skip same-song only) | 26,037 | 15,960, 102, 60 | 4 |
| one parent per cluster, undirected rows dropped | 11,654 | 33, 32, 27 | 0 |
| one parent per cluster, undirected rows take a free slot | 20,277 | 46, 46, 42 | 0 |

On the live DB (after the cuts) the last row gives 20,097 kept, largest 46,
none ≥ 50.

### Proposal counts from a fresh full run (2026-11-06)

Full dry run on a copy of the live DB with every enabled learned row deleted
(tombstones, provider, manual and cleanup rows kept), v19 +
`match.learned.rhai`, Jev on. 2,623,353 entry pairs scored in 574 s:
74,423 merge, 168,696 relate, 43,398 defer before Jev (28,094 after).
Two-pass numbers are derived from the same verdicts, so merged views are
approximated by their member pairs.

| | one pass (today) | two-pass | change |
|---|---|---|---|
| Jev calls (defers) | 43,398 | 22,010 cluster pairs (10,921 defers already inside a merged cluster) | −49% |
| — tracks | 33,256 | 12,975 | −61% |
| — releases / artists | 5,628 / 4,500 | 5,476 / 3,547 | −3% / −21% |
| relation-head calls | 177,078 | ≤ 64,831 | −63% |
| relate proposals | 168,696 entry pairs | 60,599 cluster pairs | −64% |

Learned edition groups (sizes in clusters) built from those fresh proposals:

| | edges | largest groups | groups ≥ 50 |
|---|---|---|---|
| today's rule | — | 16,703, 162, 112 | 5 |
| one parent, undirected take a free slot | 24,594 | 164, 131, 130 | not counted |
| one parent, undirected dropped | 14,371 | 31, 31, 29 | 0 |

The hairball forms again from scratch under today's rule, so it is
structural, not a one-off. 40% of fresh relate proposals carry no direction,
and the free-slot fallback for them is the weak point. The direction tiers
in "Pass 2" have to do better than that fallback, or undirected learned
proposals are dropped. 12.2k learned rows hit a cluster whose parent slot was already
taken; most of them repeat a link inside the same song. 31% of learned rows
have no recorded direction (`derived_entry` in `extra`).

## Design

### Pass 1: identity

`score_candidates` already sorts merges first. Change it to:

1. Score every entry candidate pair for identity only. `Relate` verdicts are
   ignored in this pass, so the script can skip its relation head (see
   "Script contract").
2. Apply `Merge` verdicts.
3. Reload `SoftIdentityProjection` (or extend it in memory with the merges
   just written) so `canon()` reflects them.

Defer, distinct and the barrier/exclusion pre-filters are unchanged.

### Merged cluster views

`EntryInfo` already stores every per-source attribute as a sorted set (an
entry is itself a group of sources), so a cluster's view is the union of its
members' `EntryInfo`s: `pairs`, `aliases`, `sourced_aliases`, `durations`,
`release_dates`, `songs`, `peer_entry_ids`, `track_positions`, … with
`entry_id` = the identity-canonical id. `pair_facts_json` is keyed by
`(source, identifier)` and works unchanged. Embedding vectors: the
canonical member's, or re-embed the merged `best_title` (to decide in
implementation; the embed cache is keyed by entry).

The model was trained on entry-sized views; merged clusters have larger sets.
Validation compares pass-2 verdicts on merged views with best-member-pair
verdicts.

### Pass 2: editions

1. Map the entry candidate pairs to `(canon(a), canon(b))`, drop pairs inside
   one cluster, and dedupe. Rescore on the merged views only the cluster
   pairs where pass 1 saw a relate or defer on some member pair (74k in the
   fresh run). Rescoring every cluster pair would add 1.42M scorer calls.
   Keep `Relate` verdicts with an `EDITION_KINDS` kind; a `Merge` verdict here
   is not applied (identity is pass 1's job) but counted, since it means pass
   1 missed a merge. Rows are written between the two canonical entry ids.
2. Resolve the child side of each proposal:
   - the script's `derived_side`, when set;
   - else, if one side is a known original (`EditionProjection::original_of`,
     provider edges), the other side;
   - else the only side whose names carry a version marker (`marked_side`),
     then the later release date;
   - else whichever side still has a free parent slot.
3. Strongest first. For each proposal:
   - child already has a parent (trusted or learned) → skip, count as
     "slot taken";
   - child is a known original → skip;
   - same song (`songs.same`) → skip, as today (it would close a cycle);
   - `different_song` blocker → skip, as today;
   - otherwise write the row, mark the child's slot taken, `songs.join`.

`KnownRelations` loads the taken slots: every cluster that is the derived side
of an enabled edition row (trusted, or learned from an earlier run). The
incremental path (`match_changed_entries`, `match_entries`) runs through the
same `score_candidates`, so it gets the rule for free.

A pass-1 merge can join two clusters that each already have a parent. Both
rows stay: merges are trusted, and the two parents are almost always the same
song. Count these in the summary.

### Script contract

`decide(ctx, a, b)` stays. The host sets `ctx.phase` to `"identity"` or
`"edition"`. A script that ignores it still works (the host drops the verdicts
the phase doesn't use); `match.learned.rhai` reads it to skip the relation
head in the identity pass and the merge decision in the edition pass. The
host enforces the one-parent rule; the script doesn't need to know about it.

## Migration of the live DB

Done without rescoring: `repair_edition_parents` replays every enabled
learned edition row, strongest first, over the trusted rows, deletes the rows
the rule refuses, and records `extra.slot_child` on kept rows that name no
direction, so later runs know which slot each fills. On a 2026-11-15 copy of
the live DB: 20,954 rows kept (9,247 gain `slot_child`), 14,397 deleted
(7,264 inside one song, 6,870 slot taken, 263 deriving an original); largest
groups 418, 371, 352 → 42, 32, 32; groups ≥ 50: 84 → 0.

The rescoring migration below was the original plan:

Today's enabled learned edition rows (34.6k) were written without the rule.

1. Back up `musiclib.db`.
2. Delete (not disable) enabled `derived_from` rows with origin `heuristic` or
   `jev`. Disabled rows are tombstones (rejections) and stay; provider,
   manual and `cleanup` rows stay.
3. Run a full `softmatch --apply` scan so pass 2 rebuilds the edges with the
   rule. A full scan takes about a minute.

Open: keep learned edges inside groups the user already edited by hand
(167 edition groups, 373 entries touch a `manual` row)? They are implicitly
reviewed, so re-deriving them could undo the user's work. Default in this
plan: keep them, and seed them as trusted in pass 2.

## Validation

On a copy of the live DB, before touching the real one:

- Edition group size distribution, before and after; learned edge count.
- Sample 40 "slot taken" proposals that would have joined a *different* song
  and judge them by hand: how often was the second parent the right one?
- Sample 40 kept learned edges: precision should not drop compared to today.
- Sample 20 undirected proposals: did the direction fallback pick the right
  child?
- Merge counts must be identical to a run without the rule (pass 1 is the
  same as today).

## Not in this plan

- **Overmerge guard** in pass 1 (refuse a learned merge that would put
  two conflicting provider IDs in one cluster). Merges are mostly right
  today; separate plan if overmerges become a problem.
- **Retraining.** The labels from the player stay the long-term path for pair
  precision; this plan only limits how far an error can spread.
