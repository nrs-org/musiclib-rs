# Plan: merge jobs that run at the same time

Status: **backlog**. Not scheduled; written 2026-10-27 so the idea is on
record.

## Idea

The player runs ingests, `attach_source` jobs and one update at a time side
by side, each as its own import run with its own `State`. Merge jobs that
overlap into one run instead.

## What it would buy

- An entity reachable from two jobs is fetched and saved once (one `State`,
  one `claim`), not once per job.
- One flush and one soft-dedup pass instead of one per job.
- Batching gains less than it seems: every job already shares one HTTP
  client, so overlapping jobs' requests already land in the same coalescer
  batches.

## Open questions

- **Presets and providers.** `ingest_entries` takes one fetch-options root
  for every URL, and an update builds its own providers over a refreshing
  listing store with a quota budget. Jobs could only merge per
  (preset, providers, prune) group, as `run_update` already groups roots.
- **Latency.** A quick ingest merged into a 30-minute update would wait for
  the update's flush. Joining a traversal that's already running also needs
  roots added to it while it runs.
- **Outcomes, cancels, failures.** Each job still needs its own result
  (`entry_id`), cancelling one job must not cancel the others, and one
  `import_run` rolls back as a whole.
- **Accounting.** `http::usage` charges each job for the requests made on
  its behalf. With merged runs, a shared fetch serves several jobs, so
  per-job numbers would need a rule for which job pays.
