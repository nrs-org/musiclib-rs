# The edge server

musiclib is a metadata store, and it also plays music. The trouble is that
the server lives on your PC. When the PC is off, you can't play anything from
your phone.

You could run the whole server on a VPS, but that costs money, and a VPS has
no GPU, so you lose the faster searches. The better answer is a second, much
smaller server, the **edge server**, on a cheap VPS. A free tier is enough.

## What it does

- **Plays music.** Browse, search, shuffle, playlists and the play log all
  work. [Spotify radio](../../docs/radio.md#one-soloist-for-the-pc-and-the-edge)
  works too, if you run a Soloist next to the edge. No audio goes through the VPS: your browser plays it straight from
  YouTube, Spotify and the others.
- **Keeps your PC as the main copy.** Edits you make on the edge (plays,
  playlists, preferred versions) are sent back to the PC.
- **Holds a small copy of your library.** It's much smaller than the real
  thing. One library went from 1.3 GB to 170 MB.

## What it can't do

Import, update, find sources, fix duplicates, YouTube radio, or anything that
needs the providers. Those only work on your PC. On the edge, they answer "pc only" and
the player hides them.

## How it stays in step

Every hour, your PC pulls in the edits made on the edge, then sends the edge a
fresh copy of the library. The copy goes over SSH, and only the parts that
changed are sent.

**Pending:** that sync script, `scripts/edge-sync.py`, isn't in this repo yet.
For now it's in nrs-next, together with the code that builds the compact copy,
and both will move here. It reads its settings from
`~/.config/musiclib-rs/edge.env`: the edge's address, the SSH destination and
the data folder on the VPS.

## Setting it up

The edge is built with Nix as `musiclib-edge`. It has a NixOS module,
`services.musiclib-edge`, and `./deploy-edge` builds it on your PC and installs
it on the VPS over SSH. The details are in the
[design notes](../../docs/plan-edge-server.md).

Keep the edge on a private network, such as Tailscale. Anyone who can reach it
can control playback. Last.fm, Spotify and Discord each need to be connected on
the edge too, separately from the PC.

To use the player from a phone, see the
[hosted web app](../../docs/hosted-pwa.md). To show what you're playing in Discord,
see [Discord on the edge](../../docs/discord-edge.md).
