# AnisongDB

Which anime a library song opens, ends or plays in, and who composed and
arranged it. The provider is `src/providers/backends/anisongdb/`; its source
is `anisongdb` and its identifiers are
`https://anisongdb.com/#ann_song_id=1234`.

## The local copy

Nothing is asked of the site. The provider reads `anisongdb.db` (in the data
directory, or `ANISONGDB_MIRROR_DB`), which `anisongdb_update` fills from
files:

```sh
cargo run --release --bin anisongdb_update -- --load FILE [--load FILE] --as-of YYYY-MM-DD
```

A file is either the SQLite database AnisongDB's repository publishes
(`app/data/` in `xSardine/anisongdb-backend`) or a JSON array of its API's
song objects. `--as-of` is the date the data was read off the site. Rows from
a file replace held rows that are as old or older, never newer ones, so files
can be loaded in any order. Without the database file the provider is not
started.

The published copy is old (its latest season is Spring 2023), gives no
lengths and only ANN ids. MyAnimeList, AniList, AniDB and Kitsu ids come from
API answers; where any row of an anime has them, all its matched songs get
them.

Nothing fetches or schedules updates.

## Attaching to the library

New imports are not matched. `anisongdb_link` does all matching, over the
whole library:

```sh
cargo run --release --bin anisongdb_link -- --dry-run --report report.jsonl
cargo run --release --bin anisongdb_link
cargo run --release --bin anisongdb_link -- --remove   # take everything back
```

It backs the library up (`VACUUM INTO`) before writing. A run replaces what
the last one attached, so run it again after an update or after imports.

A matched song gets one `anisongdb` pair on its entry, linked to the source it
was recognised by. No entry is joined or split, and no artist, alias or song
entry is added. The pair follows that source when entries are split.

## Matching

Rows link to nothing a library has, so one library source has to agree on all
of:

- **Title**, compared across scripts where a reading is plain (kana and kanji
  to romaji).
- **Singers**: everyone the source lists is one of the row's, either the act
  the byline names, everyone it joins, or all of its vocalists.
  `Character (CV: Person)` counts as either.
- **No other version**: a title naming a live, cover, remix, TV size or
  similar version, a release named as live, or an entry that is a version of
  another song.
- **Length**: never a TV size. A row with full-length audio needs a source
  within 10 s of it; otherwise the source is 150–480 s long.

A row fitting two songs is held back, and so are rows of one entry that name
different composers. A title alone never matches. Missed matches are expected:
kanji read an unusual way, other romanisations, sources without a length, and
releases that list only one of the singers.

## Credits

Composer and arranger are stored as text credits and name no artist entry.
Vocals are not stored: AnisongDB's often name the band. A role the user hid,
or one any other source states for the song, is not shown from AnisongDB
(`player/roles.rs`, `gives_way`). Precedence: the user's edits, MusicBrainz
and YouTube Topic, UtaiteDB and VocaDB, AnisongDB, then credits read from
descriptions.

## Read API

`GET /api/entries/{id}/anime`

```json
{"anime": [{
  "ann_song_id": 1234,
  "kind": "opening",
  "number": 1,
  "song_name": "…",
  "song_artist": "…",
  "anime_en": "…",
  "anime_ja": "…",
  "vintage": "Spring 2019",
  "anime_type": "TV",
  "ids": {"mal": 1, "anilist": 1, "ann": 1, "anidb": 1, "kitsu": 1}
}]}
```

`kind` is `opening`, `ending` or `insert`; `number` is 0 for inserts. Fields
and ids the data lacks are absent or null. One song can be listed for several
anime. The Store Protocol's `resolve` returns the same list as `extra.anime`.

The edge player's snapshot does not carry this data, so the edge answers with
an empty list. The player does not show it yet.

## Licence

No licence is published for the data. Its authors are credited by the link on
each pair.
