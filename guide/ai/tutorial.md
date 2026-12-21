# Tutorial

This gets one artist into musiclib and playing. Allow an hour, mostly for the
first import to finish. You only need MusicBrainz and, if you like, a YouTube
key.

You need Linux or macOS and a checkout of this repo, with the commands run from
its folder. Nix is the easy way to run it. Without Nix, build with Cargo; see
the [developer guide](../../docs/DEV.md#prerequisites).

## 1. Config folder

musiclib reads its settings from one folder. Make it and copy in the files
every setup needs:

```sh
mkdir -p ~/.config/musiclib-rs/fetch_options
cp config/providers.example.yaml ~/.config/musiclib-rs/providers.yaml
cp config/http.example.yaml ~/.config/musiclib-rs/http.yaml
cp config/fetch_options/fetch_discography.yaml ~/.config/musiclib-rs/fetch_options/
```

On macOS the folder is `~/Library/Application Support/nrs-org/musiclib-rs/`.

Leave `http.yaml` as it is. It slows requests down to what MusicBrainz allows.
Without it you'll get `503` errors.

## 2. Keys

For YouTube, put a key in a `.env` file in the folder you run musiclib from:

```sh
echo 'YOUTUBE_API_KEY=your-key' > .env
```

You get the key from the [Google Cloud Console](https://console.cloud.google.com/)
by enabling the YouTube Data API. If you don't want YouTube yet, skip this.
MusicBrainz works without a key. The other sources and their keys are in
[Setting it up](configuration.md#1-keys), and you can add them whenever.

## 3. Start the server

```sh
nix run .
```

The first run builds it, which takes a while. Then open
<http://127.0.0.1:4600>. The library is empty. Keep the terminal open, because
closing it stops the server. If you skipped a key, it prints a warning about
that source at startup. That's fine.

## 4. Import an artist

Find your artist on MusicBrainz and copy the page address
(`https://musicbrainz.org/artist/...`). In the player:

1. Open **Add**.
2. Paste the address.
3. Pick the **fetch_discography** preset. **Preview** shows what it would take
   without saving anything.
4. Press **Start import**.

A line appears in the **Activity** panel on the same page. MusicBrainz allows
one request a second, so a big artist takes a few minutes. You can leave the
page while it runs.

If it finishes with failed entries, open the line in Activity to see which and
why. The usual causes are a missing key or a missing `http.yaml`. See
[When something goes wrong](usage.md#when-something-goes-wrong).

## 5. Play something

Search for the artist and open them. Their releases and songs are on the
**Details** tab, and each song lists where it can play from. Press play on one.

You're now on the **Playing** page. The sound comes from the tab you're in,
which musiclib calls the active device. Open the player in another tab or on
your phone and it shows the same song and works as a remote.

Add a few more songs to the queue, or press **Shuffle all** to play from the
whole library. If a song has nothing to play, press **Find source** and
musiclib will look on YouTube Music and Spotify. There's more in
[The player](player.md).

## 6. Get new releases

On the artist's page, press **Add as root**. musiclib checks roots for new
releases when you run an update, but it never runs one by itself. Ask it once a
day with cron (`crontab -e`):

```cron
0 6 * * * curl -s -X POST http://127.0.0.1:4600/api/update -d '{}'
```

To try it now, run the `curl` part by hand and watch Activity. If you use the
NRS dev stack, it already does this and you can skip the cron line.

## 7. Back up

The library is one file. Copy it with SQLite's backup, which is safe while the
server runs:

```sh
sqlite3 ~/.local/share/musiclib-rs/musiclib.db ".backup 'musiclib-backup.db'"
```

## Before you open it up

musiclib has no login. Anyone who can reach it can change your library and use
your connected accounts. It listens on `127.0.0.1` by default, which is fine.
To reach it from your phone, use Tailscale or a VPN, not the open internet. See
[Keep it private](usage.md#keep-it-private).

## Next

- More artists, cover singers and VTubers: [Following artists](following-artists.md)
- The same song showing twice, or a wrong merge: [The ideas behind musiclib](concepts.md#when-a-link-is-wrong)
- Spotify, Discogs, SoundCloud: [Setting it up](configuration.md)
- Radio and recommendations: [What plays next](recommendations.md)
- Last.fm: [Using musiclib](usage.md#lastfm)
- Playing while your PC is off, or on a phone: [The edge server](edge-server.md) and [the phone app](web-app-and-discord.md)
