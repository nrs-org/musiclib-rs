# YouTube radio on the edge, through the phone

Status: built, not yet run on a device or the VPS (build steps 1-4 done with
fakes standing in for the phone; the Android worker is not compiled here).
Follows the Spotify route on the edge
(`docs/radio.md`).

## Why

YouTube Music radio and the youtube.com Mix need the ytmusicapi helper
(`src/bin/ytmusicapi_server.py`), and personalization needs the account's
cookies. Anonymous requests from the VPS work, but using the account's cookies
from a datacenter address risks the account being flagged. A request that
leaves from the phone looks like the user. So the phone makes the HTTP
requests; everything else (building them, parsing the answers, the cache,
cookie rotation) stays in the helper on the VPS.

## Shape

```
helper (VPS) --HTTP--> broker (in edge) --SSE--> phone app --HTTPS--> YouTube
helper (VPS) <-------- broker <---- POST result ---- phone app <------
```

1. **Helper: a relay transport.** With `YT_RELAY_URL` set, the helper's two
   sessions (`web_session()` and the one passed to `ytmusicapi.YTMusic(
   requests_session=...)`) mount a `requests` `HTTPAdapter` whose `send()`
   posts the prepared request (method, URL, headers, body) to the broker and
   builds the `Response` from the answer. Nothing else in the helper changes:
   the request builders, parsing, `absorb_cookies` and the history pings all
   keep working. `Set-Cookie` can repeat, so the answer carries headers as a
   list of pairs; the adapter fills the response's cookie jar from them
   itself (a hand-made response has no `httplib` message for `requests` to
   read).
2. **Broker (edge binary).** Holds the phones that are connected and the
   requests waiting for one.
   - `GET /api/relay/events?device_id=…` (SSE, the phone): sends a
     `{id, method, url, headers, body_b64}` job.
   - `POST /api/relay/result` (the phone): `{id, status, headers, body_b64}`
     or `{id, error}`.
   - `POST /api/relay/fetch` (the helper, loopback only): sends a job to a
     connected phone, waits up to 25 s for the result. No phone connected:
     `503 no_relay` at once, so the radio fails fast and the client falls
     back to the shuffle mix.
   One job at a time per phone. The newest connected phone gets the job.
3. **Phone (Android service).** `PlaybackService` already holds a connection
   to the server. A second worker thread connects to the relay stream, runs
   each job with `HttpURLConnection` (redirects off, no cookies of its own,
   gzip handled, response limited to 4 MiB, 20 s timeout) and posts the
   result. It refuses any URL whose host is not `youtube.com` or a
   subdomain of it (`music.youtube.com`, `www.youtube.com`), or whose scheme
   is not `https`. This allowlist is the safety of the whole thing: without
   it a compromised edge could use the phone as an open proxy.
4. **Edge routes.** `POST /api/radio/ytmusic` and `/api/radio/youtube`,
   matching-only like the Spotify one (no stubs, no import). The shared
   part of `bin/server/youtube_radio.rs` (helper client, answer cache,
   parsing of the helper's JSON) moves into the lib next to
   `player::spotify_radio`; the server keeps its import on top.
5. **VPS.** Run the helper (`nix/ytmusicapi-server.nix`) as a system service
   on loopback with `YT_RELAY_URL=http://127.0.0.1:4610/api/relay/fetch`, and
   put `YTMUSICAPI_SERVER_URL` and the cookie files in the edge's
   environment. `scripts/edge-yt-relay.sh` (`setup`, `status`, `update`, `cookies`) is the
   sibling of `scripts/edge-soloist.sh` for this.

## Cookies

The cookies file lives on the VPS (`YOUTUBE_COOKIES_FILE`) and is sent in
request headers through the phone. The phone only relays; it does not keep
them. Rotation still works: the response's `Set-Cookie` returns through the
phone to the helper, which writes the new values. The PC's own cookie copy
(for the PC server) and the VPS's are separate logins after they diverge;
Google rotates them independently, so copy the VPS one fresh with the
existing "Copy again" flow rather than syncing files.

## Failure modes

| Case | What happens |
|---|---|
| No phone connected | broker `503 no_relay`; radio route `502`; client falls back to the shuffle mix |
| Phone drops mid-job | the job times out (25 s); same |
| YouTube answers with an error or sign-out | passes through to the helper unchanged (it already handles both) |
| Two phones | newest connection serves |
| Job for a non-YouTube URL | the phone refuses it; the helper sees a 403 |

## Not doing

- No relay for anything but YouTube hosts. No relaying of audio
  (`googlevideo.com`): playback already goes direct.
- No new account login on the phone: it carries no YouTube session.

## Build order

1. Helper adapter + a Python test with a fake broker (no phone needed).
2. Broker + routes in the edge, with a test client standing in for the phone.
3. Android worker, tested against the same fake.
4. Lib refactor of `youtube_radio.rs`, edge routes.
5. Deploy, then the real run: a radio fetched through the phone.

## Open

- Whether to relay the watch-history pings the same way. They are YouTube
  POSTs like the rest, so they would work, but history writes from a phone
  that is not the one playing may confuse YouTube's "watched on" data.
  Default: relay them too, since the account shows one history anyway.
- Background execution: Android may stop the service's worker when the app
  has been idle for long. The existing foreground notification already keeps
  the playback connection alive; the relay shares that service, so it
  should live as long as playback does. To verify on a device.
