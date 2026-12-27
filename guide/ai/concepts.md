# The ideas behind musiclib

## Entries and sources

An **entry** is anything musiclib keeps track of: a song, an artist, a
release (an album, EP or single) or a release group (all the releases of the
same album).

A **source** is where an entry comes from: a web page, like a YouTube video, a
Spotify track or a MusicBrainz recording. One entry can have many sources,
even on the same site. A song can have three YouTube uploads and two Spotify
tracks.

## Identity

Two sources have the same **identity** when they're the same song. musiclib
puts them in one entry, so you see one song and not five.

That's a simple model, and music isn't simple. An anime song and its TV size
cut aren't the same song, so they don't share an identity. They're two
**editions** of one song.

## Editions

An edition is a version of a song that comes from another one: a cover, a
remix, a live take, an instrumental, an arrangement, a TV size cut. It's
related to the original, but it's its own entry.

On the **Playing** page, a song's editions are tabs, with the original first.
Press **Prefer** on one to make it the one that plays.

## How musiclib decides

It works in two layers.

**Hard merging.** Sources know about each other. MusicBrainz lists the YouTube
and Spotify links of a recording, and so on. While it imports, musiclib follows
these links. They form a graph, and everything connected becomes one entry in
the database. musiclib trusts this graph.

It's called hard because it's expensive to undo. Those sources are now a single
entry in the database. You could delete everything and import again from
scratch, and that is more or less what unmerging does, only for the sources
involved.

**Soft guessing.** The links don't connect everything, so musiclib also
guesses. A script, [`match.rhai`](configuration.md#5-matchrhai-optional),
compares titles, artists and lengths. The guess is only a link between two
entries. They stay separate in the database, the player shows them together,
and it's easy to take back.

This runs by itself after every import, on the entries that are new or changed.
There's also a command, `softmatch`, that runs it over the whole library. You
probably never need it. It's for a library you imported before you had a
script.

## When a link is wrong

A database can be wrong too, and a bad link merges two different songs.

To fix it, open the entry's page and press **Unmerge…**. It draws the entry's
sources and the links between them. Cut the wrong lines and press **Split**.

musiclib remembers that those two are *not* the same (this is a **barrier**),
then imports those sources again with that in mind. They come back as separate
entries, and they stay separate every time you import after that. It has to
fetch again, so it can take a while. The **Kept apart** list on the same
panel has an **Undo**.

Fixes for the soft layer are lighter. On an entry's **Graph** tab:

- **Merge with…** says "this is a duplicate of that entry".
- **Add relation** says "this is a cover (or remix, and so on) of that entry".

Both can be undone at any time.

**Unlink** on a link in the graph is different: it's your word that the two
are not the same. They stay apart for good, also when a third entry matches
both, and when a source says they're one. Only you can take that back, with
**Link** on the same line.
