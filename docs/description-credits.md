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
weak). The NRS store protocol lists them with `"origin": "description"`, without
the weak ones. Artist pages and bylines don't list them yet.

## Storage

`description_credit` and `description_read` in `musiclib.db`, keyed by the
video's pair `(youtube, https://youtu.be/ID)`, never by an entry id, so they
follow the video through merges and splits. Nothing is written to
`contribution`, `entry` or `entry_relation`: matching never sees these
credits.

A name is linked to an artist already on the song (decided on read), else to
the only artist in the library known by it, else kept as text. No artist is
ever created.
A name that is only a YouTube handle (`@name`) is that channel's artist, shown
by their own name (also decided on read).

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
in the last 7 days that were never read, newest first, up to 500 a night.

A video is read when its song lacks a writer (composer, lyricist or writer) or
a singer (`vocal`, backing included; an uploader or listed artist is not one),
going by the same roles that decide what shows. A title that says it is
instrumental or off vocal needs no singer. Complete songs get no read mark:
they are looked at again each night for free.

A video counts as read once asked about, or when its lookup found nothing to
ask (no job named, a Topic channel's, or gone). A failure is noted in the
report and never fails the update; a failed lookup leaves its videos unread.
The checks are the Python files in `src/pipeline/description_credits/`, built
into the binary. Among them: "Composition" next to the video's staff
(animation, movie, direction) is compositing when another line says who
composed.

Off unless all of these are set (server's `.env`):

| Variable | |
| --- | --- |
| `MUSICLIB_DESCRIPTION_CREDITS` | `on` |
| `OPENROUTER_API_KEY` | the model (DeepSeek V4.1 Flash on Morph) |
| `YOUTUBE_API_KEY` | descriptions, 1 unit per 50 videos |
| `MUSICLIB_DESCRIPTION_CREDITS_BUDGET` | US$ a night, default 0.05 |
| `MUSICLIB_PYTHON` | default `python3` |

A description costs about $0.00008, so the default cap is some 500 of them.
What is over waits for the next night, behind newer videos: after a large
import the oldest can leave the 7 days unread. A catch-up picks them up.

```sh
cargo run --release --bin description_credits -- nightly --dry-run   # counts, asks nothing
```

## After an import by hand

A song added in the player, or given data with "Get full info", doesn't wait
for the night: its new videos are read in the background once the import is
done, by the same rules and out of the same nightly budget. A failure is
logged and left to the next night. Radio tracks, plays and NRS's own imports
wait for the nightly step.

## Catch-up

```sh
cargo run --release --bin description_credits -- catch-up --dry-run
cargo run --release --bin description_credits -- catch-up [--days 14] [--budget 0.25]
```

First drops the `nightly:%` read marks that cost nothing (songs once passed
over, and descriptions with nothing to ask, which are looked up once more).
Paid marks and `import:%` marks stay. Then it reads videos fetched in the last
`--days`, with no limit but `--budget`, which is apart from the nights'. Its
batches are `catchup:%`. Results are stored every 200 videos, so a stopped run
can be started again. `--dry-run` looks descriptions up (YouTube quota) and
writes nothing.
