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
  GET /radio/<video_id>[?limit=<n>][&signed_out=1]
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

  GET /youtube/next/<video_id>[?signed_out=1][&want=<n>]
    youtube.com's (not YouTube Music's) watch page for the video, read from
    the InnerTube API: {"playlist_id", "title", "personalized", "tracks",
    "related"}. "tracks" is the video's Mix (the RD<video_id> playlist the
    watch page autoplays), the seed left out; "related" is the "Up next"
    sidebar's videos, which aren't all music. A Mix answers one window of
    about 25 videos; with want, it is read deeper (the same Mix, window
    after window, at most four calls) until n videos are in. Tracks are in the /radio
    shape, "artists" being the channel. Personalized when signed in with
    YouTube cookies (below).

  GET /account
    The YouTube account the helper is signed in with: {"signed_in", "name",
    "handle", "photo", "source", "label", "ytmusic_auth_file"}. "source" is
    "browser" (copied from a browser profile, named by "label"), "pasted",
    "file" (a cookies file put there by hand) or null.
  GET /account/browsers
    Browser profiles on this machine to copy the YouTube login from, most
    recently used first: [{"id", "label", "youtube_login"}], where
    "youtube_login" says whether the profile has a YouTube session cookie.
  POST /account/import {"browser": id}
    Copies the profile's youtube.com cookies (only those) into the cookies
    file, through `yt-dlp --cookies-from-browser`; answers like /account.
  POST /account/paste {"text"}
    Saves pasted cookies: a cookies.txt, a Cookie header, or a request's
    headers copied from the browser. Answers like /account.
  DELETE /account
    Signs out: deletes the cookies file. (Not YTMUSIC_AUTH_FILE.)
  The /account endpoints answer only clients on this machine.

  POST /history/start {"key", "video_id", "list"?}
    Adds the video to the signed-in account's youtube.com and YouTube Music
    histories (kept apart, each feeding its own recommendations), the way
    their web players do: reads each player's playback tracking URLs
    (InnerTube /player, WEB and WEB_REMIX) and sends the "playback started"
    ping. Keeps the session under "key" (the musiclib play id); a key
    already started is left alone. {"recorded", "resumed", "histories":
    ["youtube", "music"], "reasons": {history: why it wasn't recorded}}.
    "list" ({"id", "history": "youtube" | "music"}) is the playlist the
    track plays from (a radio), told to that history.
  POST /history/progress {"key", "listened_seconds", "segments"?, "position"?, "final"?}
    Sends each history the watch-time ping for what was heard since the
    last report: "segments" ([[from, to], ...] positions) when given, else
    the time heard since. "final" marks the play's last report (the track
    ended or was skipped). Waits for a start still in progress.
    {"reported"}; 404 for an unknown key (the helper restarted).
  Sessions are kept in memory, HISTORY_TTL after their last report. The
  /history endpoints also answer only clients on this machine.

Signing in: the radio and mixes endpoints use the YouTube Music account
whose request headers are in YTMUSIC_AUTH_FILE (default
$XDG_CONFIG_HOME/musiclib-rs/ytmusic-auth.json), made with
`ytmusicapi browser --file <path>` from a logged-in music.youtube.com
request, or failing that the YouTube cookies below. Without either they work
signed out (radio is then not personalized). /youtube/next signs in with the cookies in YOUTUBE_COOKIES_FILE
(default $XDG_CONFIG_HOME/musiclib-rs/youtube-cookies.txt, Netscape
cookies.txt format), or failing that the cookie header of the YouTube Music
auth file: the same Google session. The other endpoints always run signed out.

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

import base64
import email.message
import hashlib
import http.cookiejar
import io
import json
import os
import re
import shutil
import sqlite3
import subprocess
import sys
import tempfile
import threading
import time
import urllib.parse
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

import requests
import requests.adapters
import requests.cookies
import requests.structures
import requests.utils
import urllib3
import ytmusicapi

_local = threading.local()


def client() -> ytmusicapi.YTMusic:
    """This thread's YTMusic client."""
    if not hasattr(_local, "yt"):
        _local.yt = ytmusicapi.YTMusic(requests_session=with_relay(requests.Session()))
    return _local.yt


def config_dir() -> str:
    config = os.environ.get("XDG_CONFIG_HOME") or os.path.expanduser("~/.config")
    return os.path.join(config, "musiclib-rs")


def auth_file() -> str:
    return os.environ.get("YTMUSIC_AUTH_FILE") or os.path.join(config_dir(), "ytmusic-auth.json")


YT_ORIGIN = "https://www.youtube.com"
YT_UA = "Mozilla/5.0 (X11; Linux x86_64; rv:140.0) Gecko/20100101 Firefox/140.0"


def cookies_file() -> str:
    return os.environ.get("YOUTUBE_COOKIES_FILE") or os.path.join(config_dir(), "youtube-cookies.txt")


def youtube_cookie() -> "str | None":
    """The Cookie header for youtube.com: YOUTUBE_COOKIES_FILE, else the
    YouTube Music auth file's cookie, else None (signed out)."""
    path = cookies_file()
    if os.path.isfile(path):
        jar = http.cookiejar.MozillaCookieJar(path)
        jar.load(ignore_discard=True, ignore_expires=True)
        cookie = "; ".join(f"{c.name}={c.value}" for c in jar if c.domain.lstrip(".").endswith("youtube.com"))
        return cookie or None
    if os.path.isfile(auth_file()):
        with open(auth_file()) as f:
            headers = {k.lower(): v for k, v in json.load(f).items()}
        return headers.get("cookie")
    return None


def sapisid_hash(cookie: str) -> "str | None":
    """The Authorization header InnerTube wants alongside the cookies."""
    jar = dict(part.strip().split("=", 1) for part in cookie.split(";") if "=" in part)
    sapisid = jar.get("SAPISID") or jar.get("__Secure-3PAPISID")
    if not sapisid:
        return None
    ts = str(int(time.time()))
    digest = hashlib.sha1(f"{ts} {sapisid} {YT_ORIGIN}".encode()).hexdigest()
    return f"SAPISIDHASH {ts}_{digest}"


_ytcfg_lock = threading.Lock()
_ytcfg: dict = {}  # cookie -> (fetched at, client version, visitor data)
YTCFG_TTL = 3600


def relay_url() -> "str | None":
    """YT_RELAY_URL: the edge's relay broker, which has a phone make the
    requests (docs/plan-yt-relay.md). Unset, requests leave from here."""
    return os.environ.get("YT_RELAY_URL") or None


class RelayAdapter(requests.adapters.BaseAdapter):
    """Sends a prepared request through the relay broker instead of the
    network: POST {method, url, headers, body_b64} to `broker`, answered
    {status, headers: [[name, value], ...], body_b64}. The body comes back
    already decoded (the phone handles gzip); the answer's Set-Cookie
    headers fill the cookie jars as a direct response's would."""

    def __init__(self, broker: str, post=None):
        super().__init__()
        self.broker = broker
        self._post = post or requests.post

    def send(self, request, stream=False, timeout=None, verify=True, cert=None, proxies=None):
        job = {
            "method": request.method,
            "url": request.url,
            "headers": [[k, v] for k, v in request.headers.items()],
            "body_b64": base64.b64encode(_body_bytes(request.body)).decode(),
        }
        # The broker waits up to 25 s for the phone, so wait a little longer.
        reply = self._post(self.broker, json=job, timeout=35)
        if reply.status_code != 200:
            try:
                detail = reply.json().get("error") or reply.text
            except ValueError:
                detail = reply.text
            raise requests.ConnectionError(f"relay: {reply.status_code}: {detail}", request=request)
        return self.build_response(request, reply.json())

    def build_response(self, request, answer: dict):
        pairs = [(k, v) for k, v in answer["headers"]]
        body = base64.b64decode(answer.get("body_b64") or "")
        msg = email.message.Message()
        for name, value in pairs:
            msg[name] = value  # Message keeps repeats (Set-Cookie)
        # What requests reads a response's cookies through.
        raw = urllib3.HTTPResponse(
            body=io.BytesIO(body), status=answer["status"], preload_content=False, decode_content=False,
        )
        raw._original_response = type("Original", (), {"msg": msg})()
        response = requests.Response()
        response.status_code = answer["status"]
        response.headers = requests.structures.CaseInsensitiveDict(_joined(pairs))
        response.raw = raw
        response.url = request.url
        response.request = request
        response.encoding = requests.utils.get_encoding_from_headers(response.headers)
        response._content = body
        response._content_consumed = True
        requests.cookies.extract_cookies_to_jar(response.cookies, request, raw)
        return response

    def close(self):
        pass


def _body_bytes(body) -> bytes:
    if body is None:
        return b""
    return body.encode() if isinstance(body, str) else bytes(body)


def _joined(pairs: list) -> dict:
    """Headers by name, a repeated one joined with ", " (Set-Cookie too:
    the jar reads the separate values from the message instead)."""
    out: dict = {}
    for name, value in pairs:
        out[name] = f"{out[name]}, {value}" if name in out else value
    return out


def with_relay(session):
    """`session`, its HTTPS requests through the relay when YT_RELAY_URL is set."""
    broker = relay_url()
    if broker:
        session.mount("https://", RelayAdapter(broker))
    return session


def web_session():
    """This thread's requests session for youtube.com."""
    if not hasattr(_local, "web"):
        _local.web = with_relay(requests.Session())
        _local.web.headers.update({"User-Agent": YT_UA, "Accept-Language": "en"})
    return _local.web


def ytcfg(cookie: "str | None") -> tuple:
    """(client version, visitor data) from youtube.com's front page."""
    key = cookie or ""
    with _ytcfg_lock:
        hit = _ytcfg.get(key)
        if hit and time.time() - hit[0] < YTCFG_TTL:
            return hit[1], hit[2]
    headers = {"Cookie": cookie} if cookie else {}
    resp = web_session().get(f"{YT_ORIGIN}/", headers=headers, cookies={"CONSENT": "YES+1"}, timeout=20)
    absorb_cookies(resp, cookie)
    html = resp.text
    version = re.search(r'"INNERTUBE_CLIENT_VERSION":"([^"]+)"', html)
    visitor = re.search(r'"VISITOR_DATA":"([^"]+)"', html)
    if not version:
        raise RuntimeError("youtube.com's page has no INNERTUBE_CLIENT_VERSION")
    out = (version.group(1), visitor.group(1) if visitor else None)
    with _ytcfg_lock:
        _ytcfg[key] = (time.time(), *out)
    return out


# ---------- signing in from the settings page ----------

# Where the cookies came from, next to the cookies file.
def account_meta_file() -> str:
    return cookies_file() + ".source.json"


FIREFOX_ROOTS = [("Firefox", "~/.mozilla/firefox"), ("Zen", "~/.zen"), ("LibreWolf", "~/.librewolf"),
                 ("Floorp", "~/.floorp"), ("Waterfox", "~/.waterfox")]
CHROMIUM_ROOTS = [("chrome", "Chrome", "~/.config/google-chrome"), ("chromium", "Chromium", "~/.config/chromium"),
                  ("brave", "Brave", "~/.config/BraveSoftware/Brave-Browser"), ("vivaldi", "Vivaldi", "~/.config/vivaldi"),
                  ("edge", "Edge", "~/.config/microsoft-edge"), ("opera", "Opera", "~/.config/opera")]


def has_youtube_login(db: str, firefox: bool) -> bool:
    """Whether the cookie database has a YouTube session cookie (by name:
    values aren't read)."""
    table, host = ("moz_cookies", "host") if firefox else ("cookies", "host_key")
    try:
        con = sqlite3.connect(f"file:{db}?immutable=1", uri=True)
        try:
            row = con.execute(
                f"SELECT 1 FROM {table} WHERE {host} LIKE '%youtube.com' AND name IN ('SAPISID', '__Secure-3PAPISID') LIMIT 1"
            ).fetchone()
        finally:
            con.close()
        return row is not None
    except sqlite3.Error:
        return False


def browser_profiles() -> list:
    """Cookie-holding browser profiles here, most recently used first:
    [{"id" (a yt-dlp --cookies-from-browser spec), "label", "youtube_login"}]."""
    found = []
    for name, root in FIREFOX_ROOTS:
        root = os.path.expanduser(root)
        for db in sorted(profile_glob(root, "*/cookies.sqlite")):
            profile = os.path.dirname(db)
            pname = os.path.basename(profile).split(".", 1)[-1]
            found.append((os.path.getmtime(db), {"id": f"firefox:{profile}", "label": f"{name} ({pname})",
                                                 "youtube_login": has_youtube_login(db, True)}))
    for key, name, root in CHROMIUM_ROOTS:
        root = os.path.expanduser(root)
        for db in sorted(profile_glob(root, "*/Cookies") + profile_glob(root, "*/Network/Cookies")):
            profile = db.split("/Network/Cookies")[0] if db.endswith("/Network/Cookies") else os.path.dirname(db)
            found.append((os.path.getmtime(db), {"id": f"{key}:{profile}", "label": f"{name} ({os.path.basename(profile)})",
                                                 "youtube_login": has_youtube_login(db, False)}))
    found.sort(key=lambda f: -f[0])
    seen, out = set(), []
    for _, b in found:
        if b["id"] not in seen:
            seen.add(b["id"])
            out.append(b)
    return out


def profile_glob(root: str, pattern: str) -> list:
    import glob

    return glob.glob(os.path.join(glob.escape(root), pattern))


_cookie_lock = threading.Lock()


def write_private(target: str, text: str) -> None:
    tmp = target + ".tmp"
    fd = os.open(tmp, os.O_WRONLY | os.O_CREAT | os.O_TRUNC, 0o600)
    with os.fdopen(fd, "w") as f:
        f.write(text)
    os.replace(tmp, target)


def cookie_lines(cookies: list) -> str:
    lines = ["# Netscape HTTP Cookie File", "# youtube.com cookies for musiclib's ytmusicapi helper. Private."]
    for domain, name, value, path, secure, expiry in cookies:
        lines.append("\t".join([domain, "TRUE" if domain.startswith(".") else "FALSE", path or "/",
                                 "TRUE" if secure else "FALSE", str(int(expiry or 0)), name, value]))
    return "\n".join(lines) + "\n"


def absorb_cookies(resp, sent_cookie: "str | None") -> None:
    """Google rotates session cookies (the *PSIDTS ones): when a response
    to a signed-in request sets new values for cookies the file holds,
    write them there, so the copy keeps up instead of being signed out."""
    if not sent_cookie or not os.path.isfile(cookies_file()):
        return
    updates = {c.name: c for c in resp.cookies if c.domain.lstrip(".").endswith("youtube.com") and c.value}
    if not updates:
        return
    with _cookie_lock:
        jar = http.cookiejar.MozillaCookieJar(cookies_file())
        try:
            jar.load(ignore_discard=True, ignore_expires=True)
        except (OSError, http.cookiejar.LoadError):
            return
        rows, changed = [], False
        for c in jar:
            new = updates.get(c.name)
            if new is not None and new.value != c.value:
                rows.append((c.domain, c.name, new.value, c.path, c.secure, new.expires or c.expires))
                changed = True
            else:
                rows.append((c.domain, c.name, c.value, c.path, c.secure, c.expires))
        if changed:
            write_private(cookies_file(), cookie_lines(rows))
            print(f"[ytmusicapi_server] kept {', '.join(sorted(n for n in updates if n in {r[1] for r in rows}))} YouTube rotated",
                  file=sys.stderr)


def read_meta() -> dict:
    try:
        with open(account_meta_file()) as f:
            return json.load(f)
    except (OSError, ValueError):
        return {}


def logged_out(d: dict) -> bool:
    return d.get("responseContext", {}).get("mainAppWebResponseContext", {}).get("loggedOut", True)


_fresh_lock = threading.Lock()
_fresh = {"checked": 0.0, "copied": 0.0}
# How often a login copied from a browser is checked, and how soon after
# one re-copy another may run.
FRESH_CHECK_EVERY = 600
RECOPY_GAP = 300


def fresh_cookie(force_check: bool = False) -> "str | None":
    """youtube_cookie(), but a login copied from a browser that YouTube
    has signed out (its copy went stale) is copied again from that browser,
    which keeps its own session current. Checked at most every
    FRESH_CHECK_EVERY seconds unless `force_check`."""
    cookie = youtube_cookie()
    if not cookie:
        return None
    meta = read_meta()
    if meta.get("source") != "browser" or not meta.get("browser"):
        return cookie
    with _fresh_lock:
        now = time.time()
        if not force_check and now - _fresh["checked"] < FRESH_CHECK_EVERY:
            return cookie
        _fresh["checked"] = now
        try:
            if not logged_out(innertube("account/account_menu", {}, cookie)):
                return youtube_cookie()
        except Exception as exc:
            print(f"[ytmusicapi_server] checking the YouTube login: {exc}", file=sys.stderr)
            return cookie
        if now - _fresh["copied"] < RECOPY_GAP:
            return cookie
        _fresh["copied"] = now
        try:
            import_from_browser(meta["browser"])
            print(f"[ytmusicapi_server] YouTube signed the login out; copied it again from {meta.get('label')}",
                  file=sys.stderr)
        except Exception as exc:
            print(f"[ytmusicapi_server] copying the YouTube login again: {exc}", file=sys.stderr)
        return youtube_cookie()


def write_youtube_cookies(cookies: list, source: dict) -> None:
    """Saves `cookies` ([(domain, name, value, path, secure, expiry)]) as
    the cookies file (owner-only), and where they came from."""
    os.makedirs(os.path.dirname(cookies_file()), exist_ok=True)
    with _cookie_lock:
        write_private(cookies_file(), cookie_lines(cookies))
        write_private(account_meta_file(), json.dumps(source))
    with _ytcfg_lock:
        _ytcfg.clear()
    _fresh["checked"] = time.time()


def import_from_browser(spec: str) -> None:
    """Copies the youtube.com cookies of browser profile `spec` (one of
    browser_profiles()) through yt-dlp, which decrypts Chromium's."""
    known = {b["id"]: b for b in browser_profiles()}
    if spec not in known:
        raise ValueError(f"unknown browser profile: {spec}")
    ytdlp = os.environ.get("YTDLP_PATH") or shutil.which("yt-dlp")
    if not ytdlp:
        raise RuntimeError("yt-dlp isn't on the helper's PATH (or YTDLP_PATH)")
    # yt-dlp exports the whole browser's cookies: keep that in a private
    # directory, take the youtube.com ones and delete the rest.
    with tempfile.TemporaryDirectory(prefix="ytcookies-") as tmp:
        out = os.path.join(tmp, "all.txt")
        # No URL: yt-dlp saves the cookies, then stops with a usage error.
        proc = subprocess.run([ytdlp, "--ignore-config", "--no-warnings", "--cookies-from-browser", spec, "--cookies", out],
                              capture_output=True, text=True, timeout=60)
        if not os.path.isfile(out):
            err = [l for l in proc.stderr.splitlines() if "provide at least one URL" not in l and "--help" not in l]
            raise RuntimeError("yt-dlp couldn't read the browser's cookies: " + (" ".join(err).strip() or f"exit {proc.returncode}"))
        jar = http.cookiejar.MozillaCookieJar(out)
        jar.load(ignore_discard=True, ignore_expires=True)
        cookies = [(c.domain, c.name, c.value, c.path, c.secure, c.expires) for c in jar
                   if c.domain.lstrip(".").endswith("youtube.com")]
    if not any(c[1] in ("SAPISID", "__Secure-3PAPISID") for c in cookies):
        raise RuntimeError(f"{known[spec]['label']} isn't logged in to YouTube: log in there first")
    write_youtube_cookies(cookies, {"source": "browser", "browser": spec, "label": known[spec]["label"]})


def save_pasted(text: str) -> None:
    """Saves pasted cookies: cookies.txt lines, a Cookie header, or a
    request's headers (a "cookie:" line among them)."""
    text = text.strip()
    cookies = []
    tab_lines = [l for l in text.splitlines() if l.count("\t") >= 6 and not l.startswith("#")]
    if tab_lines:
        for l in tab_lines:
            domain, _, path, secure, expiry, name, value = l.split("\t")[:7]
            if domain.lstrip(".").endswith("youtube.com"):
                cookies.append((domain, name, value, path, secure == "TRUE", int(expiry or 0)))
    else:
        header = text
        for line in text.splitlines():
            if line.lower().startswith("cookie:"):
                header = line.split(":", 1)[1]
                break
        for part in header.split(";"):
            if "=" in part:
                name, value = part.strip().split("=", 1)
                cookies.append((".youtube.com", name, value, "/", True, 0))
    if not any(c[1] in ("SAPISID", "__Secure-3PAPISID") for c in cookies):
        raise ValueError("no YouTube login in that text: paste youtube.com's cookies (SAPISID among them)")
    write_youtube_cookies(cookies, {"source": "pasted", "label": "pasted cookies"})


def sign_out() -> None:
    for path in (cookies_file(), account_meta_file()):
        if os.path.isfile(path):
            os.remove(path)
    with _ytcfg_lock:
        _ytcfg.clear()


def account_status() -> dict:
    """Who the helper is signed in as on youtube.com."""
    status = {"signed_in": False, "name": None, "handle": None, "photo": None, "source": None, "label": None,
              "ytmusic_auth_file": os.path.isfile(auth_file())}
    if os.path.isfile(cookies_file()):
        status["source"], status["label"] = "file", cookies_file()
        meta = read_meta()
        if meta:
            status["source"], status["label"] = meta.get("source"), meta.get("label")
    cookie = fresh_cookie(force_check=True)
    if not cookie:
        return status
    d = innertube("account/account_menu", {}, cookie)
    header = {}
    for action in d.get("actions") or []:
        popup = action.get("openPopupAction", {}).get("popup", {}).get("multiPageMenuRenderer", {})
        header = popup.get("header", {}).get("activeAccountHeaderRenderer", {}) or header
    status["signed_in"] = not logged_out(d)
    status["name"] = text_of(header.get("accountName"))
    status["handle"] = text_of(header.get("channelHandle"))
    thumbs = header.get("accountPhoto", {}).get("thumbnails") or []
    status["photo"] = thumbs[0]["url"] if thumbs else None
    return status


def innertube(endpoint: str, body: dict, cookie: "str | None") -> dict:
    """POSTs `body` to youtube.com's InnerTube `endpoint` as the WEB client,
    signed in with `cookie` when given."""
    version, visitor = ytcfg(cookie)
    headers = {
        "Origin": YT_ORIGIN,
        "X-Origin": YT_ORIGIN,
        "X-Youtube-Client-Name": "1",
        "X-Youtube-Client-Version": version,
    }
    if cookie:
        headers["Cookie"] = cookie
        auth = sapisid_hash(cookie)
        if auth:
            headers["Authorization"] = auth
            headers["X-Goog-AuthUser"] = "0"
    client = {"clientName": "WEB", "clientVersion": version, "hl": "en"}
    if visitor:
        client["visitorData"] = visitor
    r = web_session().post(
        f"{YT_ORIGIN}/youtubei/v1/{endpoint}?prettyPrint=false",
        json={"context": {"client": client}, **body},
        headers=headers,
        timeout=20,
    )
    r.raise_for_status()
    absorb_cookies(r, cookie)
    return r.json()


def text_of(v) -> "str | None":
    if not isinstance(v, dict):
        return None
    if "simpleText" in v:
        return v["simpleText"]
    if "content" in v:
        return v["content"]
    runs = v.get("runs")
    return "".join(r.get("text", "") for r in runs) if runs else None


def channel_name(name: "str | None") -> list:
    if not name:
        return []
    return [name[: -len(" - Topic")] if name.endswith(" - Topic") else name]


# How many `next` calls one Mix read makes at most (the first, plus pages).
MIX_MAX_PAGES = 4


def mix_track(v: dict) -> dict:
    return {
        "video_id": v["videoId"],
        "title": text_of(v.get("title")),
        "artists": channel_name(text_of(v.get("longBylineText")) or text_of(v.get("shortBylineText"))),
        "album": None,
        "video_type": None,
    }


def youtube_next(video_id: str, signed_out: bool = False, want: int = 0) -> dict:
    """youtube.com's watch-next answer for `video_id` in its Mix. A single
    answer holds one window of the Mix (about 25 videos); with `want`, the
    Mix is read deeper, as the watch page does when it nears the window's
    end: `next` again for the window's last video, in the same playlist (up
    to `MIX_MAX_PAGES` calls, stopping once `want` videos are in or a page
    brings nothing new)."""
    playlist_id = "RD" + video_id
    cookie = None if signed_out else fresh_cookie()
    body = {"videoId": video_id, "playlistId": playlist_id}
    d = innertube("next", body, cookie)
    watch = d.get("contents", {}).get("twoColumnWatchNextResults", {})
    mix = watch.get("playlist", {}).get("playlist", {})
    tracks, seen = [], {video_id}
    page, last = d, None
    for n in range(MIX_MAX_PAGES):
        if n:
            page = innertube("next", last, cookie)
        panel = page.get("contents", {}).get("twoColumnWatchNextResults", {}).get("playlist", {}).get("playlist", {})
        fresh, last = 0, None
        for item in panel.get("contents") or []:
            v = item.get("playlistPanelVideoRenderer")
            if not v or not v.get("videoId"):
                continue
            end = v.get("navigationEndpoint", {}).get("watchEndpoint", {})
            if end.get("videoId"):
                last = {k: end[k] for k in ("videoId", "playlistId", "index", "params") if k in end}
            if v["videoId"] in seen:
                continue
            seen.add(v["videoId"])
            tracks.append(mix_track(v))
            fresh += 1
        if not want or len(tracks) >= want or not fresh or not last:
            break
    related = []
    results = watch.get("secondaryResults", {}).get("secondaryResults", {}).get("results") or []
    for item in results:
        lv = item.get("lockupViewModel")
        if lv and lv.get("contentType") == "LOCKUP_CONTENT_TYPE_VIDEO" and lv.get("contentId") not in seen:
            meta = lv.get("metadata", {}).get("lockupMetadataViewModel", {})
            rows = meta.get("metadata", {}).get("contentMetadataViewModel", {}).get("metadataRows") or []
            parts = (rows[0].get("metadataParts") or []) if rows else []
            channel = text_of(parts[0].get("text")) if parts else None
            seen.add(lv["contentId"])
            related.append({"video_id": lv["contentId"], "title": text_of(meta.get("title")),
                            "artists": channel_name(channel), "album": None, "video_type": None})
        cv = item.get("compactVideoRenderer")
        if cv and cv.get("videoId") and cv["videoId"] not in seen:
            seen.add(cv["videoId"])
            related.append({"video_id": cv["videoId"], "title": text_of(cv.get("title")),
                            "artists": channel_name(text_of(cv.get("longBylineText"))), "album": None, "video_type": None})
    return {
        "playlist_id": playlist_id,
        "title": text_of(mix.get("title")) if isinstance(mix.get("title"), dict) else mix.get("title"),
        "personalized": not logged_out(d),
        "tracks": tracks,
        "related": related,
    }


# ---------- watch history: the player's plays, reported to YouTube ----------

# One per play the musiclib server reports, by its key (the play id):
# {"video_id", "length", "started", "touched", "heard", "targets"}, a
# target being one history the play goes to: {"client", "watchtime",
# "params"}. youtube.com ("WEB") and YouTube Music ("WEB_REMIX") keep
# separate histories, and each recommends from its own.
_history_lock = threading.Lock()
_history: dict = {}
# A session not reported to for this long is dropped.
HISTORY_TTL = 6 * 3600
CPN_ALPHABET = "abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789-_"


def new_cpn() -> str:
    return "".join(CPN_ALPHABET[b & 63] for b in os.urandom(16))


def with_params(url: str, params: dict) -> str:
    """`url` with `params` set in its query, replacing any it has (the
    tracking URLs already carry some, such as len and el)."""
    parts = urllib.parse.urlsplit(url)
    query = dict(urllib.parse.parse_qsl(parts.query, keep_blank_values=True))
    query.update({k: str(v) for k, v in params.items()})
    return urllib.parse.urlunsplit(parts._replace(query=urllib.parse.urlencode(query)))


def history_ping(target: dict, url: str, params: dict, video_id: str) -> None:
    """Sends a tracking ping signed in, as the target's player would: with
    the youtube.com cookies and headers for "WEB", through the YouTube
    Music client (its own auth) otherwise."""
    url = with_params(url, {**target["params"], **params})
    if target["client"] == "WEB":
        cookie = fresh_cookie()
        if not cookie:
            raise RuntimeError("not signed in")
        headers = {**target["headers"], "Cookie": cookie, "X-Goog-AuthUser": "0",
                   "Referer": f"{YT_ORIGIN}/watch?v={video_id}"}
        auth = sapisid_hash(cookie)
        if auth:
            headers["Authorization"] = auth
        r = web_session().get(url, timeout=20, headers=headers)
        r.raise_for_status()
        absorb_cookies(r, cookie)
    else:
        yt = account()
        if yt is None:
            raise RuntimeError("not signed in to YouTube Music")
        yt._send_get_request(url).raise_for_status()


def tracking_urls(d: dict) -> tuple:
    tracking = d.get("playbackTracking") or {}
    return ((tracking.get("videostatsPlaybackUrl") or {}).get("baseUrl"),
            (tracking.get("videostatsWatchtimeUrl") or {}).get("baseUrl"))


def no_tracking(d: dict) -> str:
    status = d.get("playabilityStatus") or {}
    return status.get("reason") or status.get("status") or "no playback tracking"


def youtube_target(video_id: str) -> tuple:
    """youtube.com's player for the video: (target, playback URL, length),
    or raises with why not."""
    cookie = fresh_cookie()
    if not cookie:
        raise RuntimeError("not signed in")
    version, visitor = ytcfg(cookie)
    d = innertube("player", {"videoId": video_id}, cookie)
    if logged_out(d):
        raise RuntimeError("YouTube answered signed out")
    playback, watchtime = tracking_urls(d)
    if not playback or not watchtime:
        raise RuntimeError(no_tracking(d))
    headers = {"Origin": YT_ORIGIN, "X-Origin": YT_ORIGIN, "X-YouTube-Client-Name": "1",
               "X-YouTube-Client-Version": version}
    if visitor:
        headers["X-Goog-Visitor-Id"] = visitor
    params = {"ver": 2, "c": "WEB", "cver": version, "cplayer": "UNIPLAYER", "cpn": new_cpn()}
    length = float((d.get("videoDetails") or {}).get("lengthSeconds") or 0)
    return {"client": "WEB", "watchtime": watchtime, "params": params, "headers": headers}, playback, length


def music_target(video_id: str) -> tuple:
    """YouTube Music's player for the video, as youtube_target."""
    yt = account()
    if yt is None:
        raise RuntimeError("not signed in to YouTube Music")
    d = yt.get_song(video_id)
    playback, watchtime = tracking_urls(d)
    if not playback or not watchtime:
        raise RuntimeError(no_tracking(d))
    version = ((getattr(yt, "context", None) or {}).get("context", {}).get("client", {}).get("clientVersion"))
    params = {"ver": 2, "c": "WEB_REMIX", "cpn": new_cpn()}
    if version:
        params["cver"] = version
    length = float((d.get("videoDetails") or {}).get("lengthSeconds") or 0)
    return {"client": "WEB_REMIX", "watchtime": watchtime, "params": params}, playback, length


# How long a progress report waits for its play's start to finish (a skip
# can report before YouTube has answered the start).
START_WAIT = 30


def history_start(key: str, video_id: str, playlist: "dict | None" = None) -> dict:
    """Tells youtube.com and YouTube Music the account started playing
    `video_id`, as their web players do (the `videostatsPlaybackUrl`
    ping), and keeps the session for history_progress. `playlist`
    ({"id", "history": "youtube" | "music"}) is the playlist it plays
    from, told to that history. A key already started (a play resumed on
    another device) is left as it is. {"recorded", "resumed",
    "histories": ["youtube", "music"], "reasons": {history: why not}}."""
    ready = threading.Event()
    with _history_lock:
        now = time.time()
        for k in [k for k, s in _history.items() if now - s["touched"] > HISTORY_TTL]:
            del _history[k]
        if key in _history:
            return {"recorded": True, "resumed": True, "histories": [], "reasons": {}}
        # Held while YouTube answers, for history_progress to wait on.
        _history[key] = {"ready": ready, "touched": now, "targets": []}
    targets, reasons, length = [], {}, 0.0
    try:
        for name, make in (("youtube", youtube_target), ("music", music_target)):
            try:
                target, playback, target_length = make(video_id)
                if playlist and playlist.get("history") == name:
                    target["params"]["list"] = playlist["id"]
                history_ping(target, playback, {"cmt": "0", "rt": "0", "state": "playing"}, video_id)
            except Exception as exc:
                reasons[name] = str(exc)
                continue
            target["name"] = name
            targets.append(target)
            length = length or target_length
    finally:
        with _history_lock:
            if targets:
                _history[key] = {"video_id": video_id, "length": length, "started": time.time(),
                                 "touched": time.time(), "heard": 0.0, "targets": targets, "ready": ready}
            else:
                _history.pop(key, None)
        ready.set()
    if not targets:
        return {"recorded": False, "resumed": False, "histories": [], "reasons": reasons}
    return {"recorded": True, "resumed": False, "histories": [t["name"] for t in targets], "reasons": reasons}


def history_progress(key: str, listened: float, segments: "list | None" = None,
                     position: "float | None" = None, final: bool = False) -> "dict | None":
    """Reports watch time to each history: `segments` ([from, to]
    positions heard since the last report) when the player gave them, else
    the time heard (`listened`, the play's total) since the last report.
    `position` is where the player is; `final` marks the play's last
    report. None for an unknown key."""
    with _history_lock:
        session = _history.get(key)
    if session is None:
        return None
    session["ready"].wait(START_WAIT)
    with _history_lock:
        session = _history.get(key)
        if session is None or not session["targets"]:
            return None
        length = session["length"]
        clamp = (lambda t: max(0.0, min(t, length))) if length else (lambda t: max(0.0, t))
        if segments is not None:
            spans = [(clamp(float(a)), clamp(float(b))) for a, b in segments]
            spans = [(a, b) for a, b in spans if b > a]
            session["heard"] = max(session["heard"], listened)
        else:
            start, end = session["heard"], clamp(listened)
            spans = [(start, end)] if end > start else []
            session["heard"] = max(session["heard"], end)
        if not spans and not final:
            return {"reported": False}
        session["touched"] = time.time()
        targets, video_id, started = list(session["targets"]), session["video_id"], session["started"]
    cmt = clamp(position) if position is not None else (spans[-1][1] if spans else clamp(session["heard"]))
    if not spans:
        spans = [(cmt, cmt)]
    params = {
        "st": ",".join(f"{a:.3f}" for a, _ in spans), "et": ",".join(f"{b:.3f}" for _, b in spans),
        "cmt": f"{cmt:.3f}", "rt": f"{time.time() - started:.3f}",
        "state": "paused" if final else "playing",
    }
    if final:
        params["final"] = "1"
    reported = False
    for target in targets:
        try:
            history_ping(target, target["watchtime"], params, video_id)
            reported = True
        except Exception as exc:
            print(f"[ytmusicapi_server] {target['name']} watch time for {video_id}: {exc}", file=sys.stderr)
    return {"reported": reported}


def account() -> "ytmusicapi.YTMusic | None":
    """This thread's signed-in YouTube Music client: from the auth file, or
    else the YouTube cookies; None when there's neither."""
    path = auth_file()
    if os.path.isfile(path):
        key = ("file", os.path.getmtime(path))
        make = lambda: ytmusicapi.YTMusic(path, requests_session=with_relay(requests.Session()))  # noqa: E731
    else:
        cookie = fresh_cookie()
        if not cookie or "__Secure-3PAPISID=" not in cookie:
            return None
        key = ("cookie", cookie)
        make = lambda: ytmusicapi.YTMusic({  # noqa: E731
            "cookie": cookie,
            # ytmusicapi takes browser auth for what it is by this marker;
            # it computes the real header itself on each request.
            "authorization": "SAPISIDHASH 0_0",
            "x-goog-authuser": "0",
            "origin": "https://music.youtube.com",
            "x-origin": "https://music.youtube.com",
        }, requests_session=with_relay(requests.Session()))
    if getattr(_local, "account_key", None) != key:
        _local.account = make()
        _local.account_key = key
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


def is_empty_artist_page(response: dict) -> bool:
    """An artist page with nothing on it (common for "- Topic" channels): the
    artist header, but tabs without any content. ytmusicapi fails on it with
    a KeyError."""
    if NON_ARTIST_PAGE_KEY not in (response.get("header") or {}):
        return False
    tabs = ((response.get("contents") or {}).get("singleColumnBrowseResultsRenderer") or {}).get("tabs")
    return bool(tabs) and not any("content" in (t.get("tabRenderer") or {}) for t in tabs)


def discography(yt, channel_id: str) -> list:
    """Every album and single on a channel's artist page. A section that
    fails to load raises: a partial list would be cached as the whole one."""
    try:
        artist = yt.get_artist(channel_id)
    except KeyError as exc:
        # No artist page: no albums or singles either.
        if exc.args == (NON_ARTIST_PAGE_KEY,):
            return []
        if is_empty_artist_page(yt._send_request("browse", {"browseId": channel_id})):
            return []
        raise
    results = []
    for section_key in ("albums", "singles"):
        section = artist.get(section_key) or {}
        params = section.get("params")
        if params:
            results.extend(yt.get_artist_albums(section["browseId"], params, limit=None))
        else:
            results.extend(section.get("results") or [])
    return results


class Handler(BaseHTTPRequestHandler):
    def log_message(self, format, *args):  # noqa: A002
        print(f"[ytmusicapi_server] {self.address_string()} - {format % args}", file=sys.stderr)

    def do_GET(self):
        yt = client()
        parsed = urllib.parse.urlparse(self.path)
        path = parsed.path
        query = urllib.parse.parse_qs(parsed.query)

        if path == "/account" or path.startswith("/account/"):
            self._account_get(path)
        elif path.startswith("/youtube/next/"):
            video_id = urllib.parse.unquote(path[len("/youtube/next/"):])
            if not video_id:
                self._send_error(400, "missing video_id")
                return
            try:
                signed_out = bool(query.get("signed_out"))
                want = int((query.get("want") or ["0"])[0])
                self._send_json(200, json.dumps(youtube_next(video_id, signed_out, want)).encode())
            except Exception as exc:
                self._send_error(500, str(exc))
        elif path.startswith("/radio/"):
            video_id = urllib.parse.unquote(path[len("/radio/"):])
            if not video_id:
                self._send_error(400, "missing video_id")
                return
            try:
                signed_in = None if query.get("signed_out") else account()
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
                    results = discography(yt, channel_id)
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

    def _local_only(self) -> bool:
        """The /account endpoints handle the account's cookies: only for
        clients on this machine (the musiclib server)."""
        if self.client_address[0] in ("127.0.0.1", "::1", "::ffff:127.0.0.1"):
            return True
        self._send_error(403, "account endpoints answer only local clients")
        return False

    def _account_get(self, path: str):
        if not self._local_only():
            return
        try:
            if path == "/account":
                self._send_json(200, json.dumps(account_status()).encode())
            elif path == "/account/browsers":
                self._send_json(200, json.dumps(browser_profiles()).encode())
            else:
                self._send_error(404, f"unknown path: {path}")
        except Exception as exc:
            self._send_error(500, str(exc))

    def _history_post(self, path: str, body: dict):
        key = str(body.get("key") or "")
        if not key:
            self._send_error(400, "missing key")
            return
        try:
            if path == "/history/start":
                video_id = str(body.get("video_id") or "")
                if not re.fullmatch(r"[\w-]{11}", video_id):
                    self._send_error(400, "missing or bad video_id")
                    return
                playlist = body.get("list")
                if not (isinstance(playlist, dict) and re.fullmatch(r"[\w-]{2,64}", str(playlist.get("id") or ""))
                        and playlist.get("history") in ("youtube", "music")):
                    playlist = None
                self._send_json(200, json.dumps(history_start(key, video_id, playlist)).encode())
            else:
                segments = body.get("segments")
                if segments is not None and not (isinstance(segments, list) and all(
                        isinstance(s, list) and len(s) == 2 for s in segments)):
                    self._send_error(400, "segments must be [[from, to], ...]")
                    return
                position = body.get("position")
                answer = history_progress(key, float(body.get("listened_seconds") or 0), segments,
                                          None if position is None else float(position), bool(body.get("final")))
                if answer is None:
                    self._send_error(404, f"no history session {key}")
                else:
                    self._send_json(200, json.dumps(answer).encode())
        except Exception as exc:
            self._send_error(502, str(exc))

    def do_POST(self):
        path = urllib.parse.urlparse(self.path).path
        if path in ("/history/start", "/history/progress"):
            if not self._local_only():
                return
            try:
                length = int(self.headers.get("Content-Length") or 0)
                body = json.loads(self.rfile.read(length) or b"{}")
            except (ValueError, json.JSONDecodeError):
                self._send_error(400, "body must be JSON")
                return
            self._history_post(path, body)
            return
        if path not in ("/account/import", "/account/paste"):
            self._send_error(404, f"unknown path: {path}")
            return
        if not self._local_only():
            return
        try:
            length = int(self.headers.get("Content-Length") or 0)
            body = json.loads(self.rfile.read(length) or b"{}")
        except (ValueError, json.JSONDecodeError):
            self._send_error(400, "body must be JSON")
            return
        try:
            if path == "/account/import":
                import_from_browser(str(body.get("browser") or ""))
            else:
                save_pasted(str(body.get("text") or ""))
        except ValueError as exc:
            self._send_error(400, str(exc))
            return
        except Exception as exc:
            self._send_error(502, str(exc))
            return
        try:
            self._send_json(200, json.dumps(account_status()).encode())
        except Exception as exc:
            self._send_error(500, str(exc))

    def do_DELETE(self):
        path = urllib.parse.urlparse(self.path).path
        if path != "/account":
            self._send_error(404, f"unknown path: {path}")
            return
        if not self._local_only():
            return
        sign_out()
        try:
            self._send_json(200, json.dumps(account_status()).encode())
        except Exception as exc:
            self._send_error(500, str(exc))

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
