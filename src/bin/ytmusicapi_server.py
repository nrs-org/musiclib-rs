#!/usr/bin/env -S uv run
# /// script
# requires-python = ">=3.10"
# dependencies = [
#     "ytmusicapi>=1.7.0",
# ]
# ///
"""Minimal HTTP server exposing ytmusicapi artist data.

Endpoints:
  GET /artists/<channel_id>
    Calls ytmusicapi.YTMusic().get_artist(channel_id) and returns the JSON response.
    <channel_id> must be a YouTube channel ID starting with "UC".
  GET /search?q=<query>[&limit=<n>]
    Songs, then videos, matching <query>, flattened to the fields the player's
    source finder shows (see musiclib-rs's `find_source`).
  GET /radio/<video_id>[?limit=<n>]
    The video's radio (YouTube Music's "Start radio"), as
    {"playlist_id", "title", "personalized", "tracks": [track]}, the seed
    left out. A track is {"video_id", "title", "artists", "album",
    "video_type"}. Personalized when signed in (see below).
  GET /mixes
    The signed-in account's mixes from the Home page ("My Supermix",
    "My Mix 1", ...): [{"playlist_id", "title", "shelf"}]. 404 when not
    signed in.
  GET /mixes/<playlist_id>[?limit=<n>]
    A mix's tracks, in the /radio shape. <playlist_id> may be "supermix":
    the account's own Supermix (or else its first mix).

Signing in: the radio and mixes endpoints use the YouTube Music account
whose request headers are in YTMUSIC_AUTH_FILE (default
$XDG_CONFIG_HOME/musiclib-rs/ytmusic-auth.json), made with
`ytmusicapi browser --file <path>` from a logged-in music.youtube.com
request. Without that file they work signed out (radio is then not
personalized). The other endpoints always run signed out.

Usage:
  PORT=9001 uv run src/bin/ytmusicapi_server.py

HOST picks the address to bind (default 0.0.0.0, every interface).

Requests are served concurrently, one thread each (ytmusicapi has no async
client; its calls block on YouTube Music). Each thread keeps its own YTMusic
client, since one client's requests session isn't meant to be shared.

The musiclib-rs youtube_api channel provider reads YTMUSICAPI_SERVER_URL and calls
this server to supplement the Data API v3 channel fetch with YTMusic discography
(albums and singles) that the official API does not expose.
"""

import json
import os
import sys
import threading
import urllib.parse
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

import ytmusicapi

_local = threading.local()


def client() -> ytmusicapi.YTMusic:
    """This thread's YTMusic client."""
    if not hasattr(_local, "yt"):
        _local.yt = ytmusicapi.YTMusic()
    return _local.yt


def auth_file() -> str:
    config = os.environ.get("XDG_CONFIG_HOME") or os.path.expanduser("~/.config")
    return os.environ.get("YTMUSIC_AUTH_FILE") or os.path.join(config, "musiclib-rs", "ytmusic-auth.json")


def account() -> "ytmusicapi.YTMusic | None":
    """This thread's signed-in client, or None without an auth file."""
    path = auth_file()
    if not os.path.isfile(path):
        return None
    mtime = os.path.getmtime(path)
    if getattr(_local, "account_mtime", None) != mtime:
        _local.account = ytmusicapi.YTMusic(path)
        _local.account_mtime = mtime
    return _local.account


def watch_tracks(watch: dict, skip: str | None = None) -> list:
    """A get_watch_playlist result's tracks, flattened; `skip` left out."""
    tracks, seen = [], set()
    for t in watch.get("tracks") or []:
        vid = t.get("videoId")
        if not vid or vid == skip or vid in seen:
            continue
        seen.add(vid)
        album = t.get("album") or {}
        tracks.append({
            "video_id": vid,
            "title": t.get("title"),
            "artists": [a.get("name") for a in t.get("artists") or [] if a.get("name")],
            "album": album.get("name"),
            "video_type": t.get("videoType"),
        })
    return tracks


def home_mixes(yt: ytmusicapi.YTMusic) -> list:
    """The account's mixes on Home: playlists whose id marks a mix (RD...)."""
    mixes, seen = [], set()
    for shelf in yt.get_home(limit=6):
        for item in shelf.get("contents") or []:
            pid = (item or {}).get("playlistId")
            if not pid or not pid.startswith("RD") or pid in seen:
                continue
            seen.add(pid)
            mixes.append({"playlist_id": pid, "title": item.get("title"), "shelf": shelf.get("title")})
    return mixes


def query_limit(query: dict, default: int) -> int:
    try:
        return max(1, min(200, int((query.get("limit") or [str(default)])[0])))
    except ValueError:
        return default


class Server(ThreadingHTTPServer):
    # Room for the import's burst of requests; the default backlog (5)
    # refused connections once a few were waiting.
    request_queue_size = 64
    daemon_threads = True

# A channel without a YouTube Music artist page gets a plain channel page
# (musicVisualHeaderRenderer: Videos and Playlists shelves only), and
# get_artist raises KeyError on the artist header it expects. Any other
# KeyError is a real parse failure and stays a 500.
NON_ARTIST_PAGE_KEY = "musicImmersiveHeaderRenderer"


class Handler(BaseHTTPRequestHandler):
    def log_message(self, format, *args):  # noqa: A002
        print(f"[ytmusicapi_server] {self.address_string()} - {format % args}", file=sys.stderr)

    def do_GET(self):
        yt = client()
        parsed = urllib.parse.urlparse(self.path)
        path = parsed.path
        query = urllib.parse.parse_qs(parsed.query)

        if path.startswith("/radio/"):
            video_id = urllib.parse.unquote(path[len("/radio/"):])
            if not video_id:
                self._send_error(400, "missing video_id")
                return
            try:
                signed_in = account()
                watch = (signed_in or yt).get_watch_playlist(
                    videoId=video_id, radio=True, limit=query_limit(query, 50))
                self._send_json(200, json.dumps({
                    "playlist_id": watch.get("playlistId"),
                    "title": None,
                    "personalized": signed_in is not None,
                    "tracks": watch_tracks(watch, skip=video_id),
                }).encode())
            except Exception as exc:
                self._send_error(500, str(exc))
        elif path == "/mixes" or path.startswith("/mixes/"):
            signed_in = account()
            if signed_in is None:
                self._send_error(404, f"not signed in: no {auth_file()}")
                return
            try:
                if path == "/mixes":
                    self._send_json(200, json.dumps(home_mixes(signed_in)).encode())
                    return
                wanted = urllib.parse.unquote(path[len("/mixes/"):])
                title = None
                if wanted == "supermix":
                    mixes = home_mixes(signed_in)
                    pick = next((m for m in mixes if "supermix" in (m["title"] or "").lower()), None)
                    pick = pick or (mixes[0] if mixes else None)
                    if pick is None:
                        self._send_error(404, "no mixes on Home")
                        return
                    wanted, title = pick["playlist_id"], pick["title"]
                watch = signed_in.get_watch_playlist(playlistId=wanted, limit=query_limit(query, 50))
                self._send_json(200, json.dumps({
                    "playlist_id": wanted,
                    "title": title,
                    "personalized": True,
                    "tracks": watch_tracks(watch),
                }).encode())
            except Exception as exc:
                self._send_error(500, str(exc))
        elif path.startswith("/artists/"):
            rest = path[len("/artists/"):]
            parts = rest.split("/", 1)
            channel_id = urllib.parse.unquote(parts[0])
            if not channel_id:
                self._send_error(400, "missing channel_id")
                return

            # GET /artists/{id}  →  get_artist
            if len(parts) == 1:
                try:
                    data = yt.get_artist(channel_id)
                    self._send_json(200, json.dumps(data).encode())
                except KeyError as exc:
                    if exc.args != (NON_ARTIST_PAGE_KEY,):
                        self._send_error(500, str(exc))
                    else:
                        self._send_error(404, f"no YouTube Music artist page: {channel_id}")
                except Exception as exc:
                    self._send_error(500, str(exc))

            # GET /artists/{id}/discography
            # Returns a flat list of all albums+singles, resolving pagination internally.
            elif parts[1] == "discography":
                try:
                    try:
                        artist = yt.get_artist(channel_id)
                    except KeyError as exc:
                        # No artist page: no albums or singles either.
                        if exc.args != (NON_ARTIST_PAGE_KEY,):
                            raise
                        self._send_json(200, b"[]")
                        return
                    results = []
                    for section_key in ("albums", "singles"):
                        section = artist.get(section_key) or {}
                        params = section.get("params")
                        if params:
                            try:
                                results.extend(yt.get_artist_albums(section["browseId"], params))
                            except Exception as exc:
                                print(f"[ytmusicapi_server] get_artist_albums failed for {section_key} ({channel_id}): {exc}", file=sys.stderr)
                                results.extend(section.get("results") or [])
                        else:
                            results.extend(section.get("results") or [])
                    self._send_json(200, json.dumps(results).encode())
                except Exception as exc:
                    self._send_error(500, str(exc))

            else:
                self._send_error(404, f"unknown sub-path: {parts[1]}")
        elif path == "/search":
            q = (query.get("q") or [""])[0].strip()
            if not q:
                self._send_error(400, "missing q")
                return
            try:
                limit = max(1, min(20, int((query.get("limit") or ["8"])[0])))
            except ValueError:
                limit = 8
            try:
                results = []
                for kind in ("songs", "videos"):
                    for r in yt.search(q, filter=kind, limit=limit)[:limit]:
                        if not r.get("videoId"):
                            continue
                        album = r.get("album") or {}
                        thumbs = r.get("thumbnails") or []
                        results.append({
                            "video_id": r["videoId"],
                            "kind": kind[:-1],
                            "title": r.get("title"),
                            "artists": [a.get("name") for a in r.get("artists") or [] if a.get("name")],
                            "album": album.get("name"),
                            "duration_seconds": r.get("duration_seconds"),
                            "thumbnail": thumbs[0]["url"] if thumbs else None,
                        })
                self._send_json(200, json.dumps(results).encode())
            except Exception as exc:
                self._send_error(500, str(exc))
        elif path.startswith("/albums/"):
            browse_id = urllib.parse.unquote(path[len("/albums/"):])
            if not browse_id:
                self._send_error(400, "missing browseId")
                return
            try:
                data = yt.get_album(browse_id)
                self._send_json(200, json.dumps(data).encode())
            except Exception as exc:
                self._send_error(500, str(exc))

        else:
            self._send_error(404, f"unknown path: {path}")

    def _send_json(self, status: int, body: bytes):
        self.send_response(status)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def _send_error(self, status: int, message: str):
        body = json.dumps({"error": message}).encode()
        self._send_json(status, body)


if __name__ == "__main__":
    host = os.environ.get("HOST", "0.0.0.0")
    port = int(os.environ.get("PORT", 9001))
    server = Server((host, port), Handler)
    print(f"[ytmusicapi_server] listening on http://{host}:{port}", file=sys.stderr)
    try:
        server.serve_forever()
    except KeyboardInterrupt:
        pass
