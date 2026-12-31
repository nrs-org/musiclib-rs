# Artist page links

How artist accounts (a Spotify artist, a YouTube channel, a Discogs page, ...)
get joined into one artist. Names alone never join anything.

## Automatic joins

An account is joined to a MusicBrainz artist's entry when MusicBrainz lists
its URL under that one artist. The join is a `same_identity` row with origin
`mb_page_link`. Its `extra` records the MusicBrainz artist, the page, the
relation, the run (`batch`, Unix seconds) and why it was turned off, if it was.

No join is made when:

- MusicBrainz lists the page under two or more artists (a generic URL, or a
  collaboration's account). The importer applies the same rule, so such a page
  no longer merges those artists' entries either.
- The join would put two MusicBrainz artists in one group, directly or through
  other entries.
- A person kept the two apart (Unlink, "Different", a declared barrier),
  directly or through a third entry, or removed a link between them.
- MusicBrainz's relation is about the artist, not the artist's own page
  (`fanpage`, `interview`, `biography`, `discography`, `review`,
  `online community`).
- The artist is a placeholder (`[unknown]`, `[dialogue]`, ...).
- The account has no name (a bare link: joining it changes nothing visible).

Existing joins are never removed.

## Imports

An import never puts two MusicBrainz artists into one entry, however they are
linked: directly, through a shared page, or through a chain of pages and
database entries (`ArtistGuard` in `pipeline/flush.rs`). The link that would do
it is stored but joins nothing, so a page stays in the entry that already holds
it. A new page goes to the artist MusicBrainz's own link names, else to the
first link in sort order. An ID MusicBrainz merged into another is the same
artist, which only the self-hosted server can say. Declared barriers and manual
links still apply, and entries that hold two artists already are left whole.

Answers come from the self-hosted MusicBrainz server (`musicbrainz.base_url`,
asked without the HTTP cache) and the URL mirror. With the public server or no
mirror, the step is skipped.

**When MusicBrainz drops a link:** a full run turns off the page join if the
page is now listed under no artist, another one, or several (an artist merged
into another still counts as the same). It comes back by itself if the listing
does. A failed lookup turns nothing off, and if more than 20 joins and 10% of
them would go at once, none does.

## Suggestions

Table `artist_suggestion`, rebuilt by every full run (a skip is remembered).
Nothing in it joins anything.

- `name_and_song`: two groups share a name (also `Family Given` swapped) and at
  least one song, are not credited side by side, and are not two different
  MusicBrainz artists.
- `linked_artists`: a stored link between two groups with different
  MusicBrainz artists, such as one an import refused.
- `shared_page`, `two_artists`, `weak_relation`, `removed_link`: the
  MusicBrainz cases above that a person should see.

This is shared-song and name evidence, not the learned matcher of the round 2
experiment: that one is a Python prototype whose features are not available to
the server.

The player's **Maybe the same?** page (Settings, or the hint on an artist's
page) lists them: followed and NRS artists first, then by number of songs.
Same is a manual Link, Different a manual Unlink (a permanent barrier), and
both are kept in `dedup_feedback` (`candidate_channels = 'artist_suggestion'`,
with both accounts and what was shown in `evidence`). Skip moves it to the
end. Each can be undone on the spot.

The edge server has no such endpoints: the page says to use the PC, and the
suggestion table is not part of the edge snapshot.

## Running it

```sh
artist_links backfill            # dry run: what would be joined
artist_links backfill --apply    # join
artist_links suggest             # rebuild suggestions, join nothing
artist_links list [--batch N]
artist_links undo [--batch N]            # dry run
artist_links undo [--batch N] --apply    # off for good
```

Imports and the nightly update make page joins only with
`MUSICLIB_ARTIST_PAGE_LINKS=on`. Without it the nightly update changes no
joins, but still refreshes the suggestions.
