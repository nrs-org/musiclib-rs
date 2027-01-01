# Artist credits for NRS

`GET /nrs-store/v1/entries/{store_id}` includes `extra.credits`, an array of
the artist credits musiclib currently shows for that entry. This is an
additive, musiclib-specific field on Store Protocol 0.5. NRS can use it to
show credit evidence and prepare artist bindings and role choices.

```json
{
  "extra": {
    "credits": [
      {
        "artist": {
          "store_id": "17",
          "title": "Artist's display name",
          "kind": "artist",
          "subtitle": null,
          "release_date": null,
          "canonical_url": "https://musicbrainz.org/artist/...",
          "urls": ["https://musicbrainz.org/artist/..."],
          "edition_group": null
        },
        "name": "Name credited on this recording",
        "credited_name": "Name credited on this recording",
        "renamed": false,
        "role": "instrument",
        "roles": [
          { "role": "instrument", "attributes": ["guitar"], "known": true }
        ],
        "billing": null,
        "member_of": [],
        "main_artist": false,
        "origin": "provider",
        "source": {
          "source": "musicbrainz",
          "identifier": "https://musicbrainz.org/recording/..."
        },
        "artist_source": {
          "source": "musicbrainz",
          "identifier": "https://musicbrainz.org/artist/..."
        },
        "extra": {
          "credited_name": "Name credited on this recording",
          "attributes": ["guitar"],
          "direction": "backward"
        }
      }
    ]
  }
}
```

Each row is one assertion. `origin` is `provider`, `manual` for a credit
the user added, `text` for one a source only states as text, or `description`
for one read from a video's description; credits the user hid are left out (see [The user's edits](#the-users-edits)). `artist` is
a protocol entry summary;
its store ID is the least ID in the artist's current soft-identity
component, and its URLs span that component. Multiple assertions can refer
to that same identity. Keep their roles and source evidence when grouping
them for display. Like other store IDs, the ID is opaque to clients and may
change as entries are merged; URLs help recognize existing bindings.

`name` prefers the user's credit-name override for this entry and artist,
then the provider's credited name, then the artist's display title.
`credited_name` retains the provider's name even when an override exists;
it is null if the stored assertion has no such fact. `renamed` says whether
`name` came from an override. Artist display names and aliases are separate
from names used on individual credits.

`role` is the provider's role string, as stored. Read `roles` instead:

- `roles` is what `role` says in one vocabulary (`src/player/roles.rs`),
  MusicBrainz's relationship types and attributes, whichever source said it:
  Discogs' `Written-By, Drums [Tambourine]` is `writer` and `instrument`. A
  label the translator doesn't know is there as written, with
  `known: false`. It is empty for a credit that only bills the artist.
  Backing vocals are `vocal` with `background vocals`.
- `billing` is how the artist appears in the byline, or null: `main`;
  `featured`, behind a "feat."; `voice`, the person behind a character
  ("チノ (CV.水瀬いのり)", where the character is `main`); `uploader`, whose
  channel it is, which doesn't make them the artist. It is read off the
  source's joinphrases, so sources without them (Spotify) only say `main`.
- `member_of` lists the store IDs of the entry's billed groups the artist
  belongs to. What members do is what the group does.

`main_artist` means the provider lists the artist as a main artist; an
uploader can also have this flag. For NRS, `billing` is evidence for the
`image` and `image_feat` shares and never for what someone did. `composer`,
`lyricist`, `arranger`, `instrument` and `vocal` are evidence for `compose`,
`lyrics`, `arrange`, `inst_perform` and `vocal`. `writer` doesn't say whether
words or music, `featuring` doesn't say doing what, and a `producer` with
`executive` made no music. NRS owns its role expressions and weights.

A `text` credit comes from a video's description (YouTube's "- Topic"
channels). `artist` is the entry's credited artist, or a member of one, who
goes by that name; null when none or several do. Its `artist_source` and
`extra` are null.

A `description` credit is an LLM's reading of a video's description, listed
only for a role nothing above states ([description credits](description-credits.md)).
It is shaped like a `text` one. Bare "Music:" labels are left out.

`source` identifies the credited entry's exact provider record.
`artist_source` identifies the artist record that assertion names. `extra`
holds the stored provider metadata, or null for older/basic assertions:

- MusicBrainz listed credits retain `credited_name`, zero-based `index`
  and nonempty `joinphrase`.
- MusicBrainz recording artist relations retain `attributes`, `direction`,
  the credited name (`target-credit` when present), and other relation facts
  such as attribute IDs, dates and role type ID.
- Discogs credits retain zero-based `index`, `credited_name` (the name
  variation, falling back to the artist name), `joinphrase` and `tracks`.
- MusicBrainz work artist relations also carry `scope: "work"`, the work's
  `id`, `title`, `url`, `language` and `languages` under `work`, and the
  recording-to-work relation's qualifiers and dates under `performance`.
- Discogs release staff carry `scope: "release"`, the release URL/title
  under `release`, and the raw selector under `tracks`. A credit projected
  to an explicitly selected track also carries its `track_position`.

Rows are ordered by source key and identifier, then credit index when
present, then insertion ID. This keeps a provider's ordered list intact;
order across providers expresses no confidence ranking. Search, resolve
and suggestion subtitles use one source's main-artist line: listed artists
first, uploaders as fallback, MusicBrainz preferred. MusicBrainz joinphrases
and entry-specific name overrides are respected. Main artists the user added
replace an uploader, and otherwise follow the listed ones.

Credits span the requested entry's soft-linked duplicates. Other editions
and originals are not sources of inherited credits (the player shows some,
apart: [Inherited credits](#inherited-credits)). Work credits
are projected only from works the recording explicitly performs. Discogs
release credits are projected only through explicit matching track selectors.
Only targets whose entry type is `artist` count. An empty array means no
stored artist assertions were found; it does not establish that the credit
list is complete.

## The user's edits

The player's **edit credits** hides credits and adds missing ones. The edits
live in the `credit_edit` table (`src/musicdb/credits.rs`), one row per
credit, keyed by the source pairs of the track and of the artist plus the
role. Entry IDs are never stored, so merges, splits and reimports leave the
edits in place. A row is `hide` or `add`:

- `hide` keeps the provider's row in `contribution` and leaves it out of what
  is shown. It stays hidden when an import states it again, or when a source
  states the same role as text.
- `add` points at an artist already in the library. Its role is stored as
  given: the picker offers the tokens above, with "Main artist" as
  `listed_artist` plus `main_artist`, and free text.

The `effective_credit` view is what users see: `contribution` without the
hidden rows, plus the added ones (`manual = 1`). Readers that show credits
(pages, bylines, discographies, scrobbles, this protocol) use it. Importing
and duplicate matching use `contribution`, so an edit never changes which
entries merge. Query the view by `source, identifier` or by the artist's pair
with `IN`; SQLite can't push a join into it.

On the PC's server, `GET /api/entries/{id}/credits/edits` lists every credit,
hidden ones included, and `POST` to `…/credits/hide`, `…/credits/add` and
`…/credits/remove` changes them. The edge answers these with `409 pc_only`.

## Inherited credits

The player shows a version the credits it has from the song it was made
from, in their own "From the original" group
(`src/player/inherited.rs`, `inherited` in `GET /api/entries/{id}/credits`,
each with its originals in `from`). Nothing is copied: it is worked out from
the version relations when read, so fixing the original fixes its versions,
and removing a wrong link removes what came with it. The Store Protocol above
does not include them, so NRS never credits them.

| Version (`transformation`, else relation kind) | Inherits |
|---|---|
| cover, live, unnamed `derived_from`, any other | composer, lyricist, writer |
| remix | composer, lyricist, writer, vocal |
| instrumental, off_vocal, karaoke | composer, arranger, instrument |
| tv_size, short_ver, game_ver, edit | composer, lyricist, writer, vocal, arranger, instrument |
| arrangement | composer; lyricist and writer if the version has a vocal credit |

Nothing else is inherited: no billing, mixing, mastering, recording,
producer or release staff, and the byline is unchanged.

- A version of several kinds takes only what passes all of them.
- What a source or the user states for the version wins, one role at a time.
  A main-artist or uploader row states no role. An inherited `writer` is left
  out beside a stated composer or lyricist.
- Both ends of a relation are whole songs (soft-identity components). A
  disabled relation, one with no recorded direction, or one a different-song
  mark keeps apart passes nothing.
- A chain passes a role only if every step does, stopping at the nearest
  version that states it. Several originals (a medley) all pass theirs; a
  version linked both to a song and to another version of it uses the song.
- VocaDB's own `inherited` writers are shown in the same group, one line per
  person, and give way to a composer or lyricist stated for the version.
- Hides on the original apply. **edit credits** also hides one inherited
  credit on one version: a `credit_edit` hide on the version's own pair that
  matches no provider row.

## Import coverage

Resolve reads stored contribution edges and makes no network requests. Re-fetch affected provider records to add
newly supported credits and populate metadata discarded by earlier imports.

Each MusicBrainz recording import looks up its distinct performed works
using `work/{id}?inc=artist-rels+work-rels`. Composer, lyricist, writer,
translator, arranger and other explicit work artist roles become non-main
artist contributions with work and performance provenance. Works remain
metadata, rather than stored entries.

The same work response supplies song grouping and arrangement-source links.
Work credit lookup runs even with `resolve_original_recordings: false`.
Only directly performed works supply credits: linked original works,
translations and recordings are not recursively visited for credit
inheritance. Medleys keep credits from all performed works with separate
work IDs; repeated work relationships retain distinct performance context.
Instrumental, partial, cover and medley flags are evidence for the consumer
to interpret, without automatically assigning full-song credit shares.

A work that returns 404 contributes no credits. Other lookup or decoding
failures fail the recording fetch, so a transient failure cannot turn into
an apparently successful refresh that prunes known writing credits. These
requests use the configured MusicBrainz base URL, HTTP cache and scheduler.

Discogs release `extraartists` become release artist credits. When a track
is fetched, its own `extraartists` and explicitly matching release credits
are imported. Comma-separated positions and inclusive `A1 to B2` ranges are
matched against actual tracklist order, including multi-disc positions.
Blank selectors, unmatched ranges and ambiguous/repeated positions stay
as release-level evidence. Unlinked Discogs credits (`id: 0`) do not create
artist identities. Spotify listed artists and video uploaders remain useful
identity evidence but do not provide explicit contribution roles.

VocaDB, UtaiteDB and TouhouDB credits keep the site's role text, mostly
`Default`. Roles read from it carry `"guessed": true`, writers taken from a
cover's original version carry `"inherited": true`; both are absent otherwise.
A role also stated by another source drops the marks. See [VocaDB](VOCADB.md).

Roles no source states may come from video descriptions, with
`"from_description": true` (and `"weak_label": true` for a bare "Music:"). See
[description credits](description-credits.md).

The MusicBrainz lookup and relationship fields follow the
[API documentation](https://musicbrainz.org/doc/MusicBrainz_API#Relationships).
The real `work_beautiful_circle.json` fixture was recorded from
[the work's artist and work relations](https://musicbrainz.org/ws/2/work/449529aa-9206-48da-85e5-07e663cfb494?fmt=json&inc=artist-rels%2Bwork-rels).
Discogs selector handling follows its
[credit guidelines](https://support.discogs.com/hc/en-us/articles/360005006834-Database-Guidelines-10-Credits).

Who is in a group comes from MusicBrainz's artist relations ("member of
band", "subgroup" and "collaboration", past members included, supporting
musicians not) and is stored with the group's pair, as `members` in
`entry_source.track_extra`. A group only seen in credits has none until its
page is fetched, or `backfill_pair_extra members` runs.

## NRS consumer

The nrs-next consumer can next group assertions by artist identity, recognize
artists through `artist.urls`, and suggest roles from `roles`, `billing` and
`member_of` for the user to confirm before writing NRS credit relations. This
change only adds musiclib's data contract; the NRS relation suggestion and
write flows still need that consumer work.
