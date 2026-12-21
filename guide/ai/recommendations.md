# What plays next

When the queue runs low, and when you press **Shuffle all**, musiclib picks
tracks from a **profile**. You choose which profile each one uses in
**Settings → Recommendations**.

## Shuffle mix

Tracks from your own library. Some are picked at random. The rest come from
songs [NRS](usage.md#with-or-without-nrs) has scored, so the mix leans towards
music you've rated.

Without NRS, or if you haven't rated much, it's a plain random shuffle of your
library.

## Spotify radio

Spotify's own radio for the song that's playing. Spotify no longer gives this
to new apps, so musiclib reads it through **Soloist**, a headless Spotify
player. You need a Spotify Premium account, and you set Soloist up once:

- Install Soloist and run it on the same machine as the server.
- Pair it by picking it as a device in a Spotify app.
- Soloist builds stop working after 90 days. Update it before then.

Reading a station takes over your Spotify playback for a moment, because
Spotify allows one stream per account. The full steps are in
[Spotify radio](../../docs/radio.md#spotify-radio).

## YouTube Music radio and YouTube mix

YouTube's own suggestions for the song that's playing, read through the
ytmusicapi helper.

Signed out, everyone gets the same generic list. Signed in, you get your own
personalized one. To sign in, use **Settings → YouTube account**, which copies
your YouTube login from a browser on the server's computer.

## Blend

Several profiles at once, in the shares you pick. For example, a quarter each of
the four above. If one part has nothing to offer, the others fill in.

More detail is in [Recommendation profiles and radios](../../docs/radio.md).
