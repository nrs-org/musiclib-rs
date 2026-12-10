# Spotify radio recommendations

When the queue runs low, the player's auto-recommend continues with a batch of
20 tracks that mixes the Spotify radio of the track that is playing, like
YouTube's "Up next", with the shuffle mix. **Shuffle all settings → Spotify
radio share** sets the radio's part of each batch (50% by default); radio and
mix tracks are spread through each other. The mix fills whatever the radio
doesn't: when no queued track has a Spotify source or Soloist is unreachable,
the whole batch is the mix. At 0% the player never contacts Soloist.

Spotify's Web API recommendations endpoint is closed to new applications. The
recommendations are instead read from a [Spotify Soloist][soloist] daemon, a
headless Spotify Connect client: a Connect device can play a track's station
(`spotify:station:track:<id>`), and Soloist shows its queue.

## Setup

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

## How a station is read

The server plays the station on Soloist, pauses it at once and reads the
queue: about 50 tracks, ready within a second. Nothing is heard. Only one
station is read at a time, and each is cached for six hours.

Spotify allows one stream per account. Reading a station takes the account's
playback from whatever device had it: a phone, the desktop app, or the player's
own Spotify engine. The player takes its playback back afterwards: the track
restarts where it was, after a short gap. An album run handed to Spotify ends,
and the rest of the album plays track by track. Stations served from the cache
do not touch playback.

## Seeds and results

The seed is the playing track, or failing that the latest queued track with a
live Spotify track source. Sources of soft-linked duplicates count.

Station tracks are matched to library entries by their Spotify URL, in station
order. Each edition group appears once, and tracks already in the queue are
skipped, as are tracks played recently: **Radio skips plays from the last**
sets how recently (48 hours by default; off lets the radio bring back anything). The player asks for the radio's share of the batch and keeps the
station's order.

Station tracks missing from the library are imported with the
`no_fetch_discography` fetch options: the track, with its album and artists as
stubs. The imports run as `ingest` jobs, one after another, and later stations
include the imported tracks. A track is sent to import at most once per server
run.

## API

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

[soloist]: https://developer.spotify.com/documentation/soloist
[key]: https://developer.spotify.com/dashboard/soloist
