# Following artists

## Update roots

Say there's an artist you like and you want to keep up with their music. Add
them as a **root**. The [daily update](usage.md#keeping-it-up-to-date) then
checks every root for new releases.

Press **Add as root** on an artist's page, or on the **Add** page after pasting
a link. Roots are listed on the Add page's **Update roots** tab, a table you
can search and sort. Each root has **Update** (check it now) and a **⋯** menu:
**Preview** (what it would fetch), **Edit** (preset, tags),
**Disable** and **Remove**. Tick rows to tag, update, disable or remove many
at once. Removing a root doesn't delete what it already imported.

Give roots **tags** (`scene:vtuber`, `type:solo`) when you add them or under
**Edit**, or in bulk with **Add tag…** on selected rows. Click a tag, or
search for one in **Filter by tag**, to show only roots that have it. Pick
several to narrow down, then **Update these** checks just that set.
**Manage tags** lists every tag with its root count: rename it everywhere
(or merge it into another tag) or delete it.

Tags are `namespace:value`, any number from each namespace, and the tag list
groups them: `scene` (the musical ecosystem: `scene:vocaloid`,
`scene:anison`…), `franchise` (`franchise:love-live`), `project`
(`project:aqours`), `affiliation` (an agency or collective:
`affiliation:hololive`), `type` (what the artist is: `type:band`,
`type:vtuber`) and `role` (`role:composer`). Others are fine too: hololive roots
also use `region` (`region:jp`) and `generation` (`generation:jp-1`), and
`artist` groups an artist's roots. Plain tags work too.

A tag can **imply** another: in **Manage tags**, under Implications, add `project:aqours → franchise:love-live`
and every `project:aqours` root counts as `franchise:love-live` too, so filtering by the
bigger tag finds them without tagging each one twice. Implied tags show on a
root with a dashed outline.

## Fetch presets

Not every artist puts their music out the same way, so a **preset** tells
musiclib what to fetch. **Preview** shows what a preset would take before you
commit.

**Artist discography.** For artists who release music the usual way, on CDs
and streaming. MusicBrainz, Spotify, Discogs and YouTube Music already have
nearly all of it. Their normal YouTube channel is ignored.

**Utaite discography.** For cover singers. Their songs are mostly uploads on
YouTube or Niconico, so this takes the whole channel. It skips what doesn't
look like a song: clips, gameplay, announcements, and anything under 30
seconds or over 8 minutes. Start from the artist's MusicBrainz page, which
brings in the channels it links to.

**VTuber discography.** VTubers post streams too, and importing a whole channel
would fill your library with noise. So this preset skips every video on the
channel and reads only its playlists, keeping the ones whose titles say music
(song, cover, original, 歌ってみた and so on) and dropping the rest, like
singing streams.

If a VTuber has no song playlist, a fan may have made one. Paste its link, and
pick **vtuber_fetch_discography.yaml · playlist_all**, which takes everything
in it.

**Artist discography + YouTube uploads.** For artists who release music the
usual way and also upload songs to a YouTube channel. It's the first preset
plus the channel's songs, with the same checks as the utaite preset.

**Entry only.** Just the one entry, and nothing it links to.

**Quick (one level deep).** The link and its direct children. It's the
lightest choice and needs no config file.

Some presets list extra choices, like `· track` or `· playlist_all`. They're
for importing one kind of thing, such as a single track or a playlist.

Copy the presets you want into your config folder first
([how](configuration.md#4-fetch-presets)).

## Incomplete entries

Fetch as much as you can. An entry that's missing its children is
*incomplete*. Incomplete tracks get the wrong artist (work in progress), and
incomplete releases make recommendations worse. Artists are the exception.
They can stay partial, with only some of their discography.
