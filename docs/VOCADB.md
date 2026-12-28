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

## Joining rules

A page is a database's statement about a song or an artist, not another
upload. **It adds credits and information, and never joins two songs or artists
of the library by itself.** Sources that work this way (`vocadb`, `utaitedb`,
`touhoudb`, `anisongdb`) are listed in `providers::info_only_sources`; an
info-only provider added later goes there. Links other providers state work as
before, joins already made stay, and a person's Link or Unlink always wins.

A page attaches to **at most one** song or artist: a whole `same_identity`
group, not one entry. A group of pages alone (a song's VocaDB and UtaiteDB
pages) counts as a page.

**Which one**, among those that pass the checks below:

- Import (`flush`, `vocadb_link`, promotion): an existing one before a new one,
  then one whose title is the page's. Songs: then a video the page itself
  lists, the closest length, the older entry. Artists: then the one holding
  most of the page's profiles, then the best kind of account (MusicBrainz,
  YouTube, Niconico, Spotify, SoundCloud, VGMdb, Discogs). Two artists equal
  on all of these: neither.
- Soft-dedup: songs by title, length, the matcher's confidence, the older
  entry. Artists by a shared account, then a shared song; with several
  candidates and neither, or two equally good, none.

**Never a second one.** Once attached, a page stays with it: a video imported
later that the page lists is its own song, unless the matcher joins it to that
song on their own data. A video or profile that only the page speaks of is not
stored when the page has a song or artist to join, so that importing it later
starts fresh.

**The matcher** sees an entry's page names, lengths and credits only when the
entry is nothing but pages. Two songs or artists merge only on a verdict about
entries that are something without their pages.

**Songs, version checks.** A song page does not attach to a recording when:

- its length differs from the page's by more than 30 s;
- its title says it is a version the page's song is not (English, live,
  TV-size/short, instrumental, remix, acoustic, remake, sing-along);
- its title names someone after `feat.` / `covered by` who is not on the page;
- it credits performers, and neither they nor its title name a page singer:
  refused if one of them is not on the page at all, or if the title says it is
  a cover and the page's song is not one.

**Held joins.** A refused join is stored as a disabled `same_identity` relation
with origin `vocadb_hold`: it joins nothing, and no page takes it up again.
`dedup --list-held` prints them with the reason. To accept one, restore it in
the player's relation graph ("Show removed links").

Known gaps: a video with no length, version word or credit cannot be told from
the original, and a remaster or "rework" of the same length passes; the one
video or artist a page does attach to can still be the wrong one.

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

Anime songs come from a separate provider: [ANISONGDB.md](ANISONGDB.md).
