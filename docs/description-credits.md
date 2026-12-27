# Credits from video descriptions

An LLM reads ordinary YouTube descriptions for composer, lyricist, arranger
and vocal credits. Checks without a model keep the ones the text supports
(about 97.5% of them were right by hand in the first run). Topic descriptions
are not read: the YouTube provider parses those.

## What shows

For each song and role, in this order:

1. the user's own edits (a hidden credit of a role also keeps that role out),
2. MusicBrainz, YouTube Topic and the other providers,
3. UtaiteDB, VocaDB and TouhouDB, guessed and inherited roles included,
4. descriptions.

A description's credit shows only while nothing above states the role. That is
decided on each read, so a source that arrives later takes over by itself.
To correct a wrong one, add your own credit for the role.

In `GET /api/entries/{id}/credits`, such an entry of `roles` has
`"sources": ["description"]` and `"from_description": true`. A composer read
from a bare "Music:" also has `"weak_label": true`: that label often names the
band or the original performer, not the writer. Both fields are absent
otherwise. The player labels them "from description" ("from description?" when
weak). Artist pages, bylines and the NRS store protocol don't list them yet.

## Storage

`description_credit` and `description_read` in `musiclib.db`, keyed by the
video's pair `(youtube, https://youtu.be/ID)`, never by an entry id, so they
follow the video through merges and splits. Nothing is written to
`contribution`, `entry` or `entry_relation`: matching never sees these
credits.

A name is linked to an artist already on the song (decided on read), else to
the only artist in the library known by it, else kept as text. No artist is
ever created.

Not taken: `writer` (words, music or both), original artists, other jobs, a
"feat." read as singing, and on covers the original's singer and arranger.

## The first run's file

```sh
cargo run --release --bin description_credits -- import CREDITS.jsonl --results results/all.jsonl --dry-run
cargo run --release --bin description_credits -- import CREDITS.jsonl --results results/all.jsonl
cargo run --release --bin description_credits -- undo      # every import
```

Importing again adds nothing. `--results` marks every video the run asked
about as read, so the nightly step doesn't pay for them again. `undo` takes
`--batch` with an SQL `LIKE` pattern (`import:%`, `nightly:%`, `%`).

## Nightly

Part of the update's promotion step (`POST /api/update`, the cron job; off with
it too). It runs after the imports and before soft-dedup, over videos fetched
in the last 7 days that were never read and whose song has no composer,
lyricist or writer. A failure is noted in the report and never fails the
update. The checks are the Python files in
`src/pipeline/description_credits/`, built into the binary.

Off unless all of these are set (server's `.env`):

| Variable | |
| --- | --- |
| `MUSICLIB_DESCRIPTION_CREDITS` | `on` |
| `OPENROUTER_API_KEY` | the model (DeepSeek V4.1 Flash on Morph) |
| `YOUTUBE_API_KEY` | descriptions, 1 unit per 50 videos |
| `MUSICLIB_DESCRIPTION_CREDITS_BUDGET` | US$ a night, default 0.05 |
| `MUSICLIB_PYTHON` | default `python3` |

A description costs about $0.00008, so the default cap is some 500 of them.
What is over waits for the next night.

```sh
cargo run --release --bin description_credits -- nightly --dry-run   # counts, asks nothing
```
