# Radio recommendations

When the queue runs low, the player's auto-recommend continues with a batch of
20 tracks drawn from four sources:

- the shuffle mix;
- the [Spotify radio](#spotify-radio) of the track that is playing;
- the [YouTube Music radio](#youtube-music-radio) of that track;
- the [YouTube mix](#youtube-mix) of that track, from youtube.com.

**Shuffle all settings → Recommendation sources** is a bar split between the
four. Drag a boundary (or focus it and use the arrow keys) to move share
between its neighbours, or type a percentage; each 5% is one track of the
batch. The default is an even split. The batch's tracks from each source are
spread through each other.

The radios are read in turn (YouTube Music, YouTube, Spotify), each skipping
what the ones before picked; the mix fills whatever a radio does not deliver (no
seed, Soloist down, the helper signed out). A source at 0% is never contacted.

## Seeds and results

A radio's seed is the playing track, or failing that the latest queued track
with a live source of that radio's provider (a Spotify track, a YouTube video).
Sources of soft-linked duplicates count.

Radio tracks are matched to library entries by their source URL, in radio
order. Each edition group appears once, and tracks already in the queue are
skipped, as are tracks played recently: **Radio skips plays from the last**
sets how recently (48 hours by default; off lets the radios bring back
anything).

Radio tracks missing from the library are imported with the
`no_fetch_discography` fetch options: the track, with its album and artists as
stubs. A radio's missing tracks go to one `ingest` job, a single import run
that shares fetches and one soft-dedup pass. Radio import jobs run one after
another, and later radios include the imported tracks. A track is sent to
import at most once per server run.

## Spotify radio

Spotify's Web API recommendations endpoint is closed to new applications. The
recommendations are instead read from a [Spotify Soloist][soloist] daemon, a
headless Spotify Connect client: a Connect device can play a track's station
(`spotify:station:track:<id>`), and Soloist shows its queue.

### Setup

1. Install Soloist and generate an API key in the [Soloist dashboard][key]. A
   Spotify Premium account must generate the key. Soloist builds stop working
   90 days after their build date (exit code 10); update them before then.
2. Run the daemon with its WebSocket API enabled, on the same machine as the
   musiclib server:

   ```sh
   soloist --device-name musiclib-radio --api-key "$SOLOIST_API_KEY" --ws 127.0.0.1:9090
   ```

3. Pair it once: select the device in a Spotify app's device picker. Discovery
   uses mDNS, so a firewall must allow UDP 5353, also when the app runs on the
   same machine. Soloist keeps the session in its data directory.
   `soloist ctl status` then reports `logged in: yes`.

The server runs `soloist ctl`, which finds the daemon through its data
directory. Set `SOLOIST_BIN` when `soloist` is not on the server's `PATH`, and
`SOLOIST_WS` (`ADDR:PORT`) when the daemon uses another data directory.

### How a station is read

The server plays the station on Soloist, pauses it at once and reads the
queue: about 50 tracks, ready within a second. Nothing is heard. Only one
station is read at a time, and each is cached for six hours.

Spotify allows one stream per account. Reading a station takes the account's
playback from whatever device had it: a phone, the desktop app, or the player's
own Spotify engine. The player takes its playback back afterwards: the track
restarts where it was, after a short gap. An album run handed to Spotify ends,
and the rest of the album plays track by track. Stations served from the cache
do not touch playback.

### API

`POST /api/radio/spotify` with `{"seeds": [entry_id], "skip": [entry_id],
"limit": 20}` returns:

- `seed`: `{"entry_id", "url"}`, or `null` when no seed has a Spotify source;
- `entries`: library entry IDs to queue;
- `tracks`: every station track (`url`, `name`, `artists`, `album`) with its
  library `entry_id`, or `null`;
- `harvested`: whether the request read the station from Soloist rather than the
  cache;
- `importing`: how many tracks this request sent to import.

When Soloist is unreachable or the station does not load, the endpoint answers
`502` with the `soloist ctl` error.

## YouTube Music radio

The YouTube Music radio is YouTube Music's "Start radio" for the seed's video, read
through the ytmusicapi helper (`YTMUSICAPI_SERVER_URL`), which speaks YouTube
Music's InnerTube API. Nothing plays anywhere: the helper reads the watch
queue YouTube would play, about 50 tracks. Each radio is cached for an hour.

Signed out, the radio is the same for everyone. Signed in, YouTube
personalizes it for the account, and a batch with no YouTube seed gets the
account's Supermix instead of nothing.

### Signing in

The helper signs in with request headers copied from a logged-in
music.youtube.com session:

1. Open <https://music.youtube.com> in a browser, logged in, with the
   developer tools' Network tab open.
2. Filter for `/browse` and click a request with status 200 (scroll or open
   Library to make one).
3. Copy its request headers (Firefox: Request Headers → Raw; Chrome: Copy →
   Copy request headers).
4. Run `ytmusicapi browser --file ~/.config/musiclib-rs/ytmusic-auth.json`
   and paste them, then press Enter and Ctrl-D.

The helper reads that file on the next request; no restart is needed. Set
`YTMUSIC_AUTH_FILE` for another path. The file holds the session's cookies:
keep it private. The session lasts as long as the browser's (until it logs
out). The helper's other endpoints (search, artists, albums) stay signed out.

### API

`POST /api/radio/ytmusic` takes the same body as the Spotify endpoint and
returns:

- `seed`: `{"entry_id", "url", "playlist_id", "title"}` (`entry_id` is `null`
  for the Supermix), or `null` when no seed has a YouTube source and the helper
  is signed out;
- `entries`, `tracks`, `importing`: as for Spotify;
- `personalized`: whether the helper was signed in.

When the helper fails, the endpoint answers `502` with its error.

## YouTube mix

The YouTube mix is youtube.com's own recommendation for the seed's video: the
Mix playlist its watch page plays next (about 25 tracks), read from the
InnerTube API by the same helper. The watch page's related videos follow the
Mix, but they are not all music (clips, streams), so they count only when the
library already has them and are never imported.

Signed out, the Mix is the same for everyone. Signed in with your YouTube
cookies, YouTube personalizes the Mix and the related videos.

### Signing in with cookies

The helper reads youtube.com cookies from
`~/.config/musiclib-rs/youtube-cookies.txt` (set `YOUTUBE_COOKIES_FILE` for
another path), in the Netscape `cookies.txt` format that yt-dlp also reads.
Export it from a browser logged in to YouTube with a cookies.txt extension,
or with `yt-dlp --cookies-from-browser firefox --cookies <path> --skip-download
<any video URL>`. Without that file the helper uses the cookie line of the
YouTube Music sign-in file, which holds the same Google session.

The helper reads the cookies on every request; no restart is needed. Answers
read while signed out stay cached for up to an hour. The cookies are your
Google session: keep the file private. A browser that logs out, or rotates
the cookies, ends the session; export them again then. `personalized` in the
answer says whether YouTube treated the request as signed in.

### API

`POST /api/radio/youtube` takes the same body and answers like the YouTube
Music endpoint, with no Supermix fallback: a request with no YouTube seed gets
`seed: null`. Its `tracks` list the related videos after the Mix.

[soloist]: https://developer.spotify.com/documentation/soloist
[key]: https://developer.spotify.com/dashboard/soloist
