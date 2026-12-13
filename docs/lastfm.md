# Last.fm scrobbling

Open the player's **Settings → Last.fm**. Create an API application at
<https://www.last.fm/api/account/create>, save its API key and shared secret,
then choose **Connect Last.fm**. Follow **Authorize on Last.fm** and return to
choose **Finish connecting**. The desktop authorization flow does not need a
callback URL. The login is shared by all playback devices.

Scrobbling starts with plays begun after the account is first connected;
existing history is not automatically uploaded. Disconnecting stops submissions.
Reconnecting the same account resumes its pending submissions.

## Always-on player

Upgrade the PC server before connecting Last.fm on the edge. Open
**Settings → Last.fm** on the private edge player and authorize it
separately. Each server keeps its own `lastfm.json`. The snapshot and sync
never contain the API secret or session key. Anyone with access to the
player can manage this connection, so keep the player private.

While connected, the edge sends Now Playing and takes responsibility for
each new play with usable metadata and duration. In one transaction it
records the start, a `LastfmClaim` for that account and edge play ID, and
the frozen submission in `edge.db`. Cumulative listening time moves a play
from listening to pending at the threshold. The queue survives restarts
and library swaps. Reconnecting the same account resumes its retries.

On sync the PC records the claim before applying progress. It still keeps
the listening history and skips submission for that account, even if the
edge is retrying or the PC has assigned the play a new ID. An older PC
cannot decode a batch containing claims. Upgrade it and rerun sync.
Plays started while the edge is disconnected or lacks catalogue metadata
remain eligible for the PC's normal scrobbler. The edge never resubmits
history imported from the PC.

## Eligibility and metadata

The track must be longer than 30 seconds, and listening must reach half its
duration or four minutes, whichever is earlier. Pauses and seeks do not add
listening time. A scrobble uses the original play start timestamp, and is sent
once when eligible; it need not wait until the track ends.

Metadata is selected from the played track's identity, including its soft-linked
duplicates. A complete Spotify track title, primary listed artist and duration
is preferred, then a complete MusicBrainz recording. These fields come from the
same catalog pair. An available album from that pair's release is included.
The primary listed artist is used for tracks with multiple artists.

When the same identity has a MusicBrainz recording link, its recording MBID is
included in both scrobbles and Now Playing updates, even when Spotify supplies
the names and duration. IDs from related covers, instrumentals or other editions
are excluded. Existing queued payloads without an MBID remain readable and keep
their original metadata when retried.

YouTube video titles and channel names are never used as scrobble metadata.
A linked music video therefore scrobbles its Spotify/MB track even while playing
on YouTube. Without usable catalog metadata, the play stays local and can become
eligible after metadata is imported. Covers, live takes and instrumentals are
separate identities: scrobbling never folds them into the edition group's default.

## Persistence and failures

The library DB keeps a `scrobble_submission` outbox, keyed by Last.fm account
and play ID. Metadata and timestamp are frozen before the first request.
Accepted, ignored and permanently rejected submissions are recorded; transient
failures retry with backoff, oldest first, including after server restarts.
An invalid session requires reconnecting. Last.fm's ignored responses are
inspected even when HTTP reports success. Daily-limit responses remain pending.
Now Playing is best effort, refreshed on the next 15-second worker tick for a
new track, and never queued for retry.

Credentials and session keys are saved in `lastfm.json` beside `musiclib.db`,
with owner-only permissions on Unix. The shared secret and session key are never
returned by the status API or stored in browser localStorage. The authorization
link carries the public API key and a short-lived request token. The Settings
panel shows submission counts and the latest upstream error. The API is under
`/api/lastfm/`:

- `GET status`
- `PUT config` with `{ "api_key": "…", "secret": "…" }`
- `POST authorize` returns an authorization URL
- `POST connect` exchanges the server-held authorized token for a session
- `DELETE session` disconnects

Playback snapshots now include a persistent `play_key`, renewed for each new
track or replay. `POST /api/plays` accepts it as `session_key` and resumes the
existing row across reloads and device transfers. Progress reports include a
unique `reporter` for each engine mount; cumulative reports are idempotent per
reporter and summed into the play, preserving late reports from a former device.
Legacy clients can still use the original start/progress API.

References: [scrobbling rules and error handling](https://www.last.fm/api/scrobbling),
[scrobble parameters](https://www.last.fm/api/show/track.scrobble),
[desktop authentication](https://www.last.fm/api/desktopauth).

## Development checks

Run `cargo test --lib lastfm`, `cargo test --lib musicdb::`, and
`node scripts/test-play-log.mjs`. Last.fm HTTP integration tests use a local
mock endpoint and never submit plays to a real account.
