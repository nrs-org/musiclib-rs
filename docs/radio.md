# Recommendation profiles and radios

Auto-recommend (when the queue runs low, a batch of 20) and **Shuffle all**
each draw from a recommendation profile. A profile is a source of tracks with
its own settings, of one of these types:

- **Shuffle mix**: familiar and new tracks from the library, with the mix's
  settings (familiar share, tiers, cooldown, order).
- **Spotify radio**: the [Spotify station](#spotify-radio) of the track that
  is playing.
- **YouTube Music radio**: [YouTube Music's radio](#youtube-music-radio) of
  that track.
- **YouTube mix**: [youtube.com's Mix](#youtube-mix) of that track.
- **Blend**: other profiles in proportions, blends included.

Any number of profiles of each type can exist: two shuffle mixes with
different settings, a YouTube mix signed in and one signed out, a blend of
blends. A blend can't contain itself, directly or through another blend.

The profiles live on the server (`recommend_profiles.json` next to the
database), so every device shares them. The first time the player loads them,
it creates them from that browser's earlier settings: its shuffle mix, the
three radios, and an "Auto-recommend" blend of the four in its old source
split.

## Settings

**Settings → Recommendations** has:

- **Auto-recommend** and **Shuffle all**: the profile each uses, and how many
  tracks Shuffle all plays. The rail's dropdown next to **Shuffle all** picks
  its profile too.
- The profile list, and **+ New profile**. Select a profile to edit it:
  rename, duplicate or delete it (not while auto-recommend or Shuffle all uses
  it; deleting removes it from blends).

A shuffle mix's editor is the mix's settings, with its preview. A radio's
editor has:

- **Skip plays from the last**: leaves out tracks played this recently (48
  hours by default; off lets the radio bring back anything);
- **Account** (YouTube types): signed in with the YouTube account, or signed
  out, which gives what everyone gets, outside your listening history;
- **Play your Supermix** (YouTube Music): with nothing to seed the radio, the
  account's Supermix (or first mix) instead;
- **Also take related videos** (YouTube mix);
- **Import tracks missing from the library**: off, the radio recommends only
  what the library already has.

A blend's editor is a bar split between its parts. Drag a boundary (or focus
it and use the arrow keys) to move share between its neighbours, or type a
percentage; **split evenly** evens them, and **×** removes a part. Add parts
with **+ Add a profile**.

## How a blend fills a batch

The parts are asked for their share in turn, in the blend's order, each
skipping what the parts before it picked. A part that comes up short (no seed,
Soloist down, a radio that runs out) leaves the rest to the parts that
delivered in full, the biggest share first. The parts' tracks are spread
through each other. A part at 0% is never asked.

## Where a track came from

Each recommended track remembers its origin: what queued it (auto-recommend or
Shuffle all), the profiles it came through, and a detail, such as the mix's
tier or the track a radio was seeded by. The player view shows it above the
playing track: *From Auto-recommend › Main blend › YouTube Music radio · radio
of …*. Tracks queued by hand have no origin and show nothing.

## Seeds and results

A radio's seed is the playing track, or failing that the latest queued track
with a live source of that radio's provider (a Spotify track, a YouTube video).
Sources of soft-linked duplicates count.

Radio tracks are matched to library entries by their source URL, in radio
order. Each edition group appears once, and tracks already in the queue or
played within the profile's skip window are skipped.

Unless the profile is library-only, radio tracks missing from the library are
saved at once as stub entries (the URL and the radio's title), so the answer
recommends them right away and they play from that URL. They're then imported
in the background with the `no_fetch_discography` fetch options (the track,
with its album and artists as stubs), which fills in the same entries. A
radio's missing tracks go to one `ingest` job, a single import run that shares
fetches and one soft-dedup pass; radio import jobs run one after another. A
track is sent to import at most once per server run. If an import merges a
queued track's entry into another, the queue follows its URL to that entry.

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

The server talks to the daemon's WebSocket API directly (the protocol
`soloist ctl` uses), over one connection per station. It finds the daemon through its data directory
(`~/.local/share/soloist`, or `SOLOIST_DATA_DIR`); set `SOLOIST_WS`
(`ADDR:PORT`) when the daemon runs elsewhere or uses another data directory.

### How a station is read

The server plays the station on Soloist, pauses it at once and reads the
queue: about 50 tracks. Nothing is heard. Each step is one round trip to the
daemon: a read takes about 2.5 seconds from a daemon across the tailnet. Only one
station is read at a time, and each is cached for six hours.

Spotify allows one stream per account. Reading a station takes the account's
playback from whatever device had it: a phone, the desktop app, or the player's
own Spotify engine. The player takes its playback back afterwards: the track
restarts where it was, after a short gap. An album run handed to Spotify ends,
and the rest of the album plays track by track. Stations served from the cache
do not touch playback.

### API

The radio endpoints take `{"seeds", "skip", "limit", "options"}`; `options`
(all on by default) are a profile's `signed_in`, `import`, `related` and
`fallback`.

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

### One Soloist for the PC and the edge

Spotify gives one login per Soloist data directory, and pairing needs a
Spotify app on the same LAN, so a VPS can't be paired directly. Pair on the
PC, then move the data directory:

1. Pair as above. The login is stored in `~/.local/share/soloist`: `settings/`
   **and `cache/`** (the stored session lives in `cache/`; without it the
   daemon logs "No session to restore").
2. Stop the PC daemon for good (`soloist.enable = false`). Two daemons with
   one data directory share one device identity.
3. Copy it to the VPS, without the crash reports and runtime files:

   ```sh
   rsync -a --exclude crashpad --exclude .lock --exclude 'ws.*' \
     ~/.local/share/soloist/ vps:/var/lib/soloist/
   ```

4. Make the Soloist build a Nix GC root (`nix-store --realise <path>
   --add-root /opt/soloist`) and run it as a system service. The key goes in
   a root-only file; Soloist takes it only as an argument, so a wrapper reads
   it. Bind the WebSocket API to the tailnet address, never a public one: it
   has no login. Reading a station needs no audio device.

   ```ini
   # /etc/systemd/system/soloist.service
   [Unit]
   Description=Spotify Soloist (radio source)
   After=network-online.target tailscaled.service
   Wants=network-online.target

   [Service]
   User=soloist
   StateDirectory=soloist
   ProtectProc=invisible
   ExecStart=/bin/sh -c 'exec /opt/soloist/bin/soloist --api-key "$(cat /etc/soloist/api-key)" --device-name vps-soloist --data-dir /var/lib/soloist --ws 100.x.y.z:9090'
   Restart=on-failure
   RestartSec=5
   # 10 = expired build (90 days): restarting cannot help.
   RestartPreventExitStatus=10

   [Install]
   WantedBy=multi-user.target
   ```

5. Tell the edge where it is (a drop-in for `musiclib-edge.service`), and the
   PC server the same address if it should read from it:

   ```ini
   [Service]
   Environment=SOLOIST_WS=100.x.y.z:9090
   ```

The edge answers `POST /api/radio/spotify` only when `SOLOIST_WS` is set
(otherwise it says "pc only", as for the other sources). It matches the station to the snapshot's library and never
imports: a station track the library lacks is skipped (the edge database is
replaced on every sync). A single radio
profile that fails (Soloist down) falls back to the shuffle mix; in a blend,
the other parts take over its share.

The PC server and the edge each serialize their own harvests, not each
other's. Two stations read at the same moment on one daemon would collide;
that needs both to be in use at once.

## Signing in to YouTube

Signed in, YouTube personalizes both YouTube sources, and a batch with no
YouTube seed gets the account's YouTube Music Supermix. Sign in under
**Settings → YouTube account**:

- **Sign in with this browser's login** copies the YouTube login of a
  browser profile on the server's computer (Firefox, Zen, LibreWolf, Chrome,
  Chromium, Brave, Vivaldi, Edge, Opera), the most recently used first. The
  list marks profiles not logged in to YouTube. Log in to YouTube in that
  browser first. Chrome-family browsers encrypt their cookies with the
  desktop keyring, which may ask to be unlocked.
- **Paste cookies instead** takes a `cookies.txt` export, a `Cookie` header,
  or a request's headers copied from the browser's developer tools.

The panel then shows the account's name and where the login came from;
**Sign out** deletes the copy.

Google rotates session cookies, and a copy left behind is soon signed out. The
helper keeps up: when a YouTube answer rotates cookies the copy holds, it saves
the new values. And a login copied from a browser is checked every ten minutes
(and whenever the settings page asks): once YouTube has signed it out, the
helper copies it again from that browser, at most every five minutes. A pasted
login can't be refreshed: paste it again, or use **Copy again**, when the panel
says it no longer works. A browser that logs out of YouTube ends its login for
good.

The ytmusicapi helper keeps the login in
`~/.config/musiclib-rs/youtube-cookies.txt` (owner-only; set
`YOUTUBE_COOKIES_FILE` for another path), with only youtube.com's cookies:
copying runs `yt-dlp --cookies-from-browser` into a private temporary
directory and drops everything else. The cookies are your Google session:
keep the file private. The helper answers its account endpoints only on its
own machine, and the server never sends cookies to the player.

YouTube Music uses `~/.config/musiclib-rs/ytmusic-auth.json` instead when that
file exists (made with `ytmusicapi browser --file <path>` from a logged-in
music.youtube.com request's headers; `YTMUSIC_AUTH_FILE` sets another path).

## YouTube Music radio

The YouTube Music radio is YouTube Music's "Start radio" for the seed's video, read
through the ytmusicapi helper (`YTMUSICAPI_SERVER_URL`), which speaks YouTube
Music's InnerTube API. Nothing plays anywhere: the helper reads the watch
queue YouTube would play, about 50 tracks. Each radio is cached for an hour.

Signed out, the radio is the same for everyone; see
[Signing in to YouTube](#signing-in-to-youtube).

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

Signed out, the Mix is the same for everyone. Signed in, YouTube
personalizes the Mix and the related videos.

### API

`POST /api/radio/youtube` takes the same body and answers like the YouTube
Music endpoint, with no Supermix fallback: a request with no YouTube seed gets
`seed: null`. Its `tracks` list the related videos after the Mix.

## Profiles API

`GET /api/recommend/profiles` returns the profiles document (`{"revision": 0}`
before anything was saved). `PUT` replaces it; its `revision` must be the
stored one, or the answer is `409` with `{"current": document}`, so a device
editing an older copy doesn't overwrite another device's change. The player
owns the document's shape: `auto`, `shuffle`, `shuffleBatch`, and `profiles`,
each `{"id", "name", "type", "settings"}`; the server only checks that profile
ids are unique strings.

## YouTube account API

`/api/youtube/account` (`GET` status, `DELETE` signs out),
`/api/youtube/account/browsers` (`GET`), and `/api/youtube/account/import`
`{"browser": id}` and `/api/youtube/account/paste` `{"text"}` (`POST`) back the
settings panel. Status is `{"signed_in", "name", "handle", "photo", "source",
"label", "ytmusic_auth_file"}`; no answer carries cookies.

[soloist]: https://developer.spotify.com/documentation/soloist
[key]: https://developer.spotify.com/dashboard/soloist

### YouTube radio on the edge, through the phone

The edge answers `POST /api/radio/ytmusic` and `/youtube` (matching only,
like Spotify's) when `YTMUSICAPI_SERVER_URL` is set. A helper on a VPS would
send the account's cookies from a datacenter address, so with
`YT_RELAY_URL=http://127.0.0.1:4610/api/relay/fetch` it has the phone make
each request instead: the helper posts it to the edge's relay broker, which
passes it to the newest phone connected (the Android app opens
`/api/relay/events` while it plays) and returns the answer. The phone fetches
only `https` URLs on `youtube.com` and its subdomains. With no phone
connected the radio fails at once and the client falls back to the shuffle
mix. Setup: `scripts/edge-yt-relay.sh setup`, then `cookies`; design in
`docs/plan-yt-relay.md`.
