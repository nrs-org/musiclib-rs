# Hosted PWA

The player can also be served as a static site (Cloudflare Pages, or any
static host) that talks to your servers directly from the browser. Install
the PWA from that site, and it works whether the PC server or the always-on
edge is up.

- The site holds only static files. The browser calls the servers over the
  tailnet; neither has to be public, and no data passes through the host.
- Servers are entered in the app (first run, then Settings → App → Servers)
  and kept in the browser, never in the deployed files. The first one is used
  when it answers; the app moves to the next when it stops answering, and
  offers a switch back when the first returns (it does not take over a
  song in progress).
- Each server needs the site's exact origin in `MUSICLIB_CORS_ORIGINS`
  (comma-separated), e.g. in `.env` or the edge's environment:
  `MUSICLIB_CORS_ORIGINS=https://musiclib.example.pages.dev`. Unlisted
  origins get no CORS headers. The sensitive routes keep their
  `X-Musiclib-Spotify` header check, which makes those calls preflighted.
- On the NixOS edge module: `services.musiclib-edge.corsOrigins = [ "https://…" ];`
  (restart the unit). Elsewhere, set the variable in the service's environment.
- Playback sessions are per server: switching servers drops the old queue.
- Spotify: add the site's origin (with the trailing `/`) as a redirect URI
  in the Spotify dashboard; each server keeps its own login.

## Sharing links to the app

The manifest has a `share_target` (`/share`, GET): on Android the installed app
appears in the share sheet. Sharing a YouTube, Spotify or SoundCloud link opens
the Add page with the link filled in (the first http(s) URL in the shared url,
text or title); nothing is imported until you choose a preset and import. On
the edge, which cannot import, it says so. Not available on iOS. After a
redeploy, remove and re-add the installed app so Android registers it.

## Build and deploy

```sh
npm --prefix web run build          # generate ui.css (gitignored; Nix builds it itself)
python3 scripts/build-hosted.py     # writes dist/musiclib/
cd dist/musiclib                    # the Worker name (musiclib-rs) is in cloudflare.config.ts
cf auth login                       # once
cf deploy . --dry-run               # lists the files; no login needed
cf deploy .
```

Use `cf@latest` (for example `npx cf@latest deploy .`): an older cached
`cf` (0.15) has no directory deploy. The dry run writes `.cloudflare/` into
the folder you run it from, which is why it must be `dist/musiclib`, not
the repo root. Under direnv: `direnv exec ~/dev/nrs-org/nrs-next npx cf@latest ...`.

`build-hosted.py` copies the player's files under `assets/`, adds
`<meta name="musiclib-hosted">` to `index.html`, starts the app at `/`, and
writes `_headers`. `cf deploy <dir>` publishes the folder as an assets-only
Worker at `musiclib-rs.<account>.workers.dev` (the name is set in the generated `cloudflare.config.ts`).
Workers assets have no rewrite rules, so the build writes a
`cloudflare.config.ts` with `notFoundHandling: "single-page-application"`:
a route the host doesn't know (`/settings` on reload) gets `index.html`.
Rebuild and redeploy after frontend
changes; the service worker updates the installed app on the next visit.

## Local check

Serve `dist/musiclib/` on another port with a single-page fallback, set
`MUSICLIB_CORS_ORIGINS=http://localhost:8080`, and open it: the first-run
screen asks for the server addresses.

## Open questions

- Chrome may require a Private Network Access preflight (the servers answer
  it) or show a one-time local-network permission prompt when a public site
  calls a tailnet address. Try it from the phone before relying on it.
