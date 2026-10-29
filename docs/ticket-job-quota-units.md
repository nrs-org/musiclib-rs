# Ticket: a job's "YouTube quota units" is the player's running total

## Problem

The Jobs view shows each job's `youtube_quota_units` (e.g. "1324 YouTube
quota units") as if the job spent them. It's actually
`AppState::youtube_quota`, one `AtomicU64` created at 0 when the player
starts (`src/bin/server/main.rs:261`) and never reset. Every
`JobProgressSink` reports that shared counter as is
(`src/bin/server/ingest_progress.rs:108`), so the number includes every
earlier job and every Pacific day since the player started.

Seen 2026-10-27: a 6-root update showed 1,324 units, while the ledger had 209
for the whole day.

The daily ledger (`QuotaLedger`, `quota_usage` in `http_cache.db`) and the
budget check (`used_today`) are correct. So is the update's final report:
`UpdateReport.youtube_units` is already the run's own units
(`src/pipeline/update.rs`, `load() - units_before`). Only the live progress
field is wrong. The update could also reuse the same `units_before` for it.

## Fix

- `JobProgressSink::new` records the counter's value at the start of the job,
  and reports `current - start`.
- Keep the field name `youtube_quota_units`. The frontend
  (`index.html` ~4559, ~4735) needs no change.
- Finished jobs: the value stored in `job_run` becomes the job's own usage.
  Old rows keep the running total. Note this or leave it.

## Same bug: per-host HTTP counts

The job's `http` list (`{host, done, in_flight}`) has the same problem.
`HttpActivityClient` is created once (`src/bin/server/main.rs:294`) and shared
by every job, so `done` is the player's total since it started (39,688
`www.googleapis.com` on 2026-10-27, mid-wave). It also wraps the whole stack,
caches included, so `done` counts cache hits, not upstream calls. Fix it the
same way: record each host's `done` at the start of the job and report the
difference. `in_flight` is a live gauge and is fine as is.

## Caveat

Jobs that run at the same time share the counter, so each job's difference
also counts the other's units. Today only one update runs at a time, and
ingests are short, so this is acceptable. Exact per-job counts would need a
counter per job's HTTP client. Not worth it unless overlap becomes common.

## Optional, same area

`QuotaLedger::flush` books units to the day of the flush, not of the spend.
Units spent just before Pacific midnight can land on the next day. A few
units at most.
