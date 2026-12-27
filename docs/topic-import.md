# Adding looked-up Topic videos

`topic_import` gives songs their YouTube "- Topic" video as another source,
from a list made elsewhere (one JSON object a line with `video_id`,
`spotify_track` or `entry_now`, `status`, `wanted`, `group`, `in_nrs`,
`yt_title`). The video's description supplies its writer credits.

## What is taken

A video is added only if

- its channel is a "- Topic" channel;
- its length is within 2 s of the song's;
- its title names the song and the same version (either the Data API title or
  `yt_title`);
- one of the song's artists is on it;
- the song has no Topic video yet.

It is held back when the video is already a separate entry, one video is
listed for two songs, importing it would merge existing entries (a
MusicBrainz or VocaDB link) or tie two listed videos of separate songs
together, or the two are kept apart by hand, by a provider
or by a barrier. A video becomes its own entry, soft-linked to the song
(`same_identity`, origin `topic_import`).

## After soft-dedup

The run ends with one soft-dedup pass over the new entries. Any identity link
added since the run began that would join two things that were apart (songs or
artists), or two kept apart, is then deleted and listed in the report
(`removed_links`). Links a person makes during the run are left alone.

## Using it

```sh
topic_import --tracks tracks.jsonl --state state.json --report report.json \
    [--dry-run] [--limit N] [--budget UNITS] [--skip-softmatch]
```

- `--dry-run` selects only: no request, nothing written to the library.
- NRS songs come first; `--limit` takes that many songs.
- `videos.list` takes 50 ids a unit. `--budget` bounds the units counted
  today by the quota ledger in the HTTP cache DB.
- Responses are cached and never expire on read, so a run with the same
  `--cache-dir` as an earlier one pays no quota again.
- Resumable: run the same command again. The state file holds the links from
  before the run, so keep it until the run finishes.
- Run it with the server's environment, not while a library update runs.
  Build with `--features ffi-system` for the matcher.
