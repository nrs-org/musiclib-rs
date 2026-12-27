# Full data for name-only songs

A song is *name-only* when none of its sources was ever fetched: it only
appeared in a listing (an album's tracklist, a playlist, a radio). The
library update gives the ones you care about full data
(`pipeline::promote`).

## What is taken

A merged song (soft-identity component) with no fetched pair that is:

- played past half its length or 4 minutes (120 s when no length is known).
  Imported Last.fm plays are stored with the whole track as listened, so
  they count;
- in a playlist; or
- in NRS (`GET /api/v1/entries` of the NRS app; URL-bound tracks).

Nothing is queued. Every run selects afresh, so a night the PC was off is
caught up by the next one. Order: songs never tried before, then NRS,
playlisted, most played, most recently played. At most the cap (default 200;
600 songs took 16 minutes in a rehearsal, so 200 is about 5 minutes and
clears that backlog in three nights; later nights are small).

## What a run does

1. Searches YouTube Music (the ytmusicapi helper) by ISRC, one request a
   second, through the HTTP cache. A result is taken only if it is a *song*
   (a Topic upload) within 2 s of the song's length, naming the same version
   (remix, live, instrumental, remaster, "… ver." and so on), with title or
   artist agreeing.
2. Imports the song's URLs and that video with `no_fetch_discography`: the
   track, with its album and credited artists as stubs, no discographies.
   The ISRC lookups of the MusicBrainz and Spotify providers add more
   sources. Songs whose ISRC only the import told are searched afterwards.
3. Links the Topic video to the song (`same_identity`, origin
   `isrc_search`), unless any relation between them says they differ.
4. When turned on, an LLM reads new ordinary video descriptions for credits
   ([description credits](description-credits.md)). Topic descriptions are
   already parsed.

No soft-dedup runs per song. The update runs one pass at the end, over what
the roots and the promotion changed.

## Failures

`promote_failure` in `musiclib.db` keeps the pairs whose import gave no full
data. They are retried after 1, 7 and 30 days, then left alone. A pair a
provider reports deleted is never tried. If the helper is down, its songs
wait for the next run.

## Using it

- Nightly: `POST /api/update` over every enabled root (the cron job) includes
  it. `{"promote": false}` skips it; `{"promote": true}` adds it to an update
  of chosen roots.
- `MUSICLIB_PROMOTE=off` turns it off; `MUSICLIB_PROMOTE_CAP` sets the cap.
- By hand (server's `.env`; do not run while an update runs):
  `import --promote --dry-run` lists the selection, writing nothing but the
  table above if it is missing; `import --promote [--cap N]` runs it, then
  soft-dedup. Run it from the musiclib-rs checkout: the matcher bundle path
  in `match.rhai` is relative to the working directory.
- The player: "Get full info" in a name-only song's row menu (artist pages,
  album tracklists, playlists) imports that song at once
  (`POST /api/entries/{id}/full-info`), with soft-dedup. Hidden on a server
  that can't import (the edge copy).
