# VocaDB, UtaiteDB and TouhouDB

One provider (`src/providers/backends/vocadb/`) for three sites that run the
same software. Sources are `vocadb`, `utaitedb` and `touhoudb`; identifiers
are song pages (`https://vocadb.net/S/1234`) and artist pages
(`https://vocadb.net/Ar/56`).

## The local copy

Nothing is asked of the sites per song: their API rules count thousands of
requests a day as an attack. The provider reads `vocadb.db` in the data
directory, which `vocadb_update` fills:

```sh
cargo run --release --bin vocadb_update            # dumps, then up to 300 listing requests per site
cargo run --release --bin vocadb_update -- --max-requests 0   # dumps only
```

- A site with nothing loaded has `https://vocaloid.eu/<site>/dump.zip`
  downloaded and loaded. `--dump SITE=PATH` loads a file you already have;
  `--reload-dumps` fetches them again.
- The API's newest-first listings (100 per request, 1.5 s apart, generic
  `User-Agent`, never more than 700 requests a day per site) add what the
  dumps lack. A run resumes where the last one stopped.
- Without the database file the provider is not started.

It is made to run as a scheduled job (once a day is plenty); nothing schedules
it yet.

### What stays missing

- **VocaDB's dump is old**: it has 245,000 songs, most published up to 2020,
  while the live site's ids are past a million. The listing closes the gap at
  most 70,000 songs a day, in practice 30,000 with the default budget, so it
  takes weeks of daily runs. Until then newer songs are not found.
- Edits to songs already copied (a new video, a fixed credit) arrive only
  with a newer dump.
- The dumps list only `Original` videos. Reprints are known only for songs
  read from the API.

## Identity

A video names a song only when the page lists it as `Original` or `Reprint`,
its length is not more than 30 s shorter or 60 s longer than the song's, and
no other song of that site lists it. `Other` videos (previews, album trailers,
alternative mixes) name nothing. Disabled videos still count: the upload is
gone, the recording it was is not. The page itself states only its `Original`
videos; a reprint in the library is linked when it is imported.

An artist page states the profiles it links (MusicBrainz, YouTube, Niconico,
Twitter, Spotify, VGMdb, Discogs, SoundCloud), except links two pages of a
site share, and every link of an artist whose page would join several library
artists (`vocadb_update --library`, recomputed each run).

## Credits

A version of a voicebank (`初音ミク V4X`, `重音テトSV`) is credited as the
voice it is a version of.

The site's role text is stored as is; `player/roles.rs` reads it, using what
the page said about the artist and the song (`vocadb/roles.rs`). A role read
into `Default` is marked `guessed`: a voicebank or singer gives `vocal`, a
lyricist `lyricist`, and a producer alone on an original gives the writing
roles the page states for nobody else. Several producers, bands, circles and
cover artists stay unread. A guest (`isSupport`) or a producer singing beside
a voicebank is not counted as vocal.

Covers, remixes and other versions take composer and lyricist from the
original version's page, marked `inherited`; never the arranger or singer.
The original is also stated as an `original_relation_kind` child
(`cover`, `remix`, `arrangement`) unless `resolve_original_recordings: false`.

## Existing library

New imports find their page by video id. For videos already in the library,
run `vocadb_link` (`--dry-run` first). It reads only the local copy and backs
the library up before writing.

## Licence

The data is CC BY 4.0: entries link back to their page under the site's name
in the source list. No lyrics or pictures are copied.

## Not included: AnisongDB

Adding AnisongDB would need a permitted way to hold its data locally (it has
no public dump), a source and identifiers of its own for anime songs, a
reverse lookup that does not depend on video ids (its links are to its own
clips), so ISRC or a title-and-artist match, and a mapping of its
singer/composer/arranger lists to roles.
