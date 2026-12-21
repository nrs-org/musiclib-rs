# The phone app and Discord

## The hosted web app

The player can be hosted as a plain static website and installed on your phone
like an app. The site holds no data. Your browser talks straight to your
servers, so they don't have to be on the public internet.

**Build and publish** (the repo has a script for Cloudflare):

```sh
./deploy-frontend --dry-run   # list what it would publish
./deploy-frontend
```

It needs Node, Python and a Cloudflare account. Any static host works if you
build it yourself with `python3 scripts/build-hosted.py`, which writes the site
to `dist/musiclib/`.

**Let your servers talk to it.** On each server, set the site's exact address
in `MUSICLIB_CORS_ORIGINS`, for example
`MUSICLIB_CORS_ORIGINS=https://musiclib.example.workers.dev`. Other sites get
nothing.

**Add your servers.** On first run, the app asks for their addresses: your PC
and, if you have one, the [edge server](edge-server.md). It uses the first when
it answers and moves to the next when it doesn't. Each server keeps its own
queue.

For Spotify, add the site's address as a redirect URL in your Spotify app.

On Android, the installed app also appears in the share menu. Sharing a link
to it opens the Add page with the link filled in.

## Discord

Show what you're playing on your Discord profile. On your PC, the player does
this by itself through Discord's local connection. On the edge server it takes
a little more setup.

1. Download Discord's Social SDK from your app in the Discord developer portal.
   Build the edge with it:
   `nix build --impure .#musiclib-edge-discord`.
2. In **Settings → Discord Rich Presence**, copy the redirect URL.
3. In your Discord app's OAuth2 settings, add that URL and turn on **Public
   Client**.
4. Back in the player, enter the application ID and press **Connect Discord**.

It shares the title, artist, artwork and a link, only for public tracks.
Pausing clears it. The details are in
[Discord on the edge](../../docs/discord-edge.md).
