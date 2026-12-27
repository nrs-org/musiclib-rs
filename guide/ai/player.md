# The player

The bar at the top has five pages: **Playing**, **Search**, **Playlists**,
**Add** and **Settings**. Click an artist, release or song anywhere to open its
page.

## One player, many devices

musiclib has a single playback session, like Spotify Connect. The queue, the
current song and the volume live on the server, not in your browser.

Each open tab is a **device**. One device is active and makes the sound. The
others show the same song and act as remote controls. So you can start a song
on your PC and pause it from your phone.

Press **Devices** to switch, or **Play here** to take over. Playing
something when nothing is active makes that device the active one. If you
restart the server, the queue is still there, paused.

## The Playing page

It shows what's playing, the queue, and the song's other forms:

- **Sources.** Where the song can play from (YouTube, Spotify, SoundCloud,
  Niconico). The first one allowed in your
  [playback order](#settings) is used.
- **Editions.** Covers, remixes and so on as tabs, original first. **Prefer**
  one to make it the one that plays.

The **queue** has two parts. **Queue** is what you added yourself. **Post-queue**
is what comes after it: a shuffle or recommended batch. Songs you queue go
ahead of the Post-queue.

If a song has nothing to play, press **Find source**. It searches YouTube Music
and Spotify for it.

## Playlists

Make them on the **Playlists** page, or press the add-to-playlist button next
to any song or on a release's tracklist. Drag songs to reorder them.

## An entry's page

Open any song, artist or release.

- **Details** shows the discography or tracks, and every source and link.
- **Graph** shows how the entry connects to others. It's where you merge
  duplicates and add relations. See
  [The ideas behind musiclib](concepts.md#when-a-link-is-wrong).
- **Reimport** fetches it again from its sources. **Add as root** follows it in
  the [daily update](following-artists.md).
- **rename** changes how the entry is shown.
- **edit credits**, next to the artists, changes how an artist is named here.
  It can also hide a credit that's wrong and add one that's missing, such as
  the singer of a cover credited only to its uploader. Pick the role, then
  search for an artist who is already in your library. Reimporting keeps your
  edits, and hidden credits stay listed there with an **Undo**. This works on
  the PC only. The always-on copy shows the result after its next sync.
- **Unmerge…** splits an entry that joined things it shouldn't have. A split
  or an **Unlink** in the graph lasts until you link the two again.

## Spotify

To play Spotify tracks, you need a Spotify Premium account. In
**Settings → Spotify**, enter your Spotify app's client ID, add the redirect
URL shown there in your app's settings, and press connect. The login is kept on
the server, so every device shares it.

On a phone, only Spotify keeps playing with the screen off. That's why it's
the default source there.

## Settings

- **Playback source:** the order musiclib prefers when a song is on several
  sites. Untick one to never play it on this device.
- **Smart transitions:** play an album's tracks one after the other from
  Spotify, without gaps.
- **Recommendations:** what plays next. See [What plays next](recommendations.md).
- **Accounts:** Spotify, YouTube and [Last.fm](usage.md#lastfm).
- **Install:** add the player to your device as an app, with its own icon.
