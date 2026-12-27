"""Sync the musiclib edge server (the always-on player on the VPS) with the PC.

    edge-sync.py            one sync: pull the edge's edits, push the library

The PC is the ground truth (musiclib-rs docs/plan-edge-server.md). A sync:

1. fetches the edits made on the edge (plays, playlists, preferences,
   profiles, queued NRS scores) and has the local musiclib server apply them
   (POST /api/edge/apply: idempotent, so a failed sync can simply rerun);
2. builds a compact SQLite snapshot on the PC and sends changed pages
   to staging.db with sqlite3_rsync over SSH;
3. asks the edge to serve the new copy, with the current NRS pool and
   recommendation profiles (POST /api/edge/swap). Edits made on the edge
   while this ran are kept and applied to the new copy.

Configuration, from the environment or from KEY=VALUE lines in
$XDG_CONFIG_HOME/musiclib-rs/edge.env (the environment wins):

    NRS_EDGE_URL        the edge server, e.g. https://musiclib-edge.tail1234.ts.net
    NRS_EDGE_SSH        SSH destination for the staging copy, e.g. musiclib-edge@vps
    NRS_EDGE_DIR        the edge's data directory on the VPS (/var/lib/musiclib-edge)
    NRS_EDGE_RSYNC_EXE  sqlite3_rsync on the VPS (sqlite3_rsync, from its PATH)
    NRS_EDGE_SSH_COMMAND  the SSH program sqlite3_rsync runs (ssh)
    NRS_MUSIC_DB        the local library (~/.local/share/musiclib-rs/musiclib.db)

Exit status 3 means there was nothing to do (no edge configured).
"""

from contextlib import closing
import json
import os
from pathlib import Path
import shutil
import sqlite3
import subprocess
import sys
import tempfile
import time
import urllib.error
import urllib.request


ROOT = Path(__file__).resolve().parent.parent
MUSIC_PORT = os.environ.get("MUSICLIB_PORT") or os.environ.get("NRS_MUSIC_STORE_PORT", "4600")
MUSIC = f"http://127.0.0.1:{MUSIC_PORT}"
CONFIG = Path(os.environ.get("XDG_CONFIG_HOME", Path.home() / ".config")) / "musiclib-rs/edge.env"
SNAPSHOT_VERSION = 1


def config():
    values = {}
    if CONFIG.is_file():
        for line in CONFIG.read_text().splitlines():
            line = line.strip()
            if line and not line.startswith("#") and "=" in line:
                key, value = line.split("=", 1)
                values[key.strip()] = value.strip().strip('"').strip("'")
    values.update({k: v for k, v in os.environ.items() if k.startswith("NRS_EDGE_") or k == "NRS_MUSIC_DB"})
    return values


def http(method, url, body=None, timeout=60):
    """Return the decoded JSON body; raise on an HTTP error, with its message."""
    data = None if body is None else json.dumps(body).encode()
    request = urllib.request.Request(url, data=data, method=method,
                                     headers={"Content-Type": "application/json"})
    try:
        with urllib.request.urlopen(request, timeout=timeout) as response:
            raw = response.read()
    except urllib.error.HTTPError as error:
        raw = error.read()
        try:
            message = json.loads(raw).get("message", raw.decode(errors="replace"))
        except ValueError:
            message = raw.decode(errors="replace")
        raise RuntimeError(f"{method} {url}: {error.code} {message}") from None
    return json.loads(raw) if raw else None


def sqlite3_rsync():
    """The local sqlite3_rsync command: from PATH, else from the flake's nixpkgs."""
    found = shutil.which("sqlite3_rsync")
    if found:
        return [found]
    return ["nix", "shell", "--inputs-from", str(ROOT), "nixpkgs#sqlite-rsync", "-c", "sqlite3_rsync"]


def pc_credits(db):
    """The credits to export: with the user's edits applied (src/musicdb/credits.rs),
    or as imported when the PC's server predates those."""
    columns = "id, source, identifier, artist_source, artist_identifier, role, main_artist, extra"
    if db.execute("SELECT 1 FROM pc.sqlite_master WHERE type = 'view' AND name = 'effective_credit'").fetchone():
        return f"SELECT {columns}, manual FROM pc.effective_credit"
    return f"SELECT {columns}, 0 AS manual FROM pc.contribution"


def hidden_credits(db):
    """The credits the user hid, or no rows from a PC whose server predates that."""
    if db.execute("SELECT 1 FROM pc.sqlite_master WHERE type = 'table' AND name = 'credit_edit'").fetchone():
        return "SELECT source, identifier, artist_source, artist_identifier, role, action FROM pc.credit_edit WHERE action = 'hide'"
    return "SELECT NULL AS source, NULL AS identifier, NULL AS artist_source, NULL AS artist_identifier, NULL AS role, NULL AS action WHERE 0"


def description_credits(db):
    """Credits read from descriptions, or no rows from a PC whose server predates them."""
    columns = "source, identifier, role, name, artist_source, artist_identifier, label, line, weak, batch, created_at".split(", ")
    if db.execute("SELECT 1 FROM pc.sqlite_master WHERE type = 'table' AND name = 'description_credit'").fetchone():
        return f"SELECT {', '.join(columns)} FROM pc.description_credit"
    return "SELECT " + ", ".join(f"NULL AS {c}" for c in columns) + " WHERE 0"


def export_snapshot(source, destination):
    """Build a fresh file in a private temporary directory, never changing the PC DB."""
    with closing(sqlite3.connect(destination.as_uri() + "?mode=rwc", uri=True)) as db:
        db.execute("PRAGMA cache_size=-131072")
        db.execute("ATTACH DATABASE ? AS pc", (source.resolve().as_uri() + "?mode=ro",))
        db.execute(f"CREATE TEMP VIEW pc_credit AS {pc_credits(db)}")
        db.execute(f"CREATE TEMP VIEW pc_hidden_credit AS {hidden_credits(db)}")
        db.execute(f"CREATE TEMP VIEW pc_description_credit AS {description_credits(db)}")
        db.executescript(Path(__file__).with_name("edge-snapshot.sql").read_text())
        db.execute("DROP VIEW temp.pc_credit")
        db.execute("DROP VIEW temp.pc_hidden_credit")
        db.execute("DROP VIEW temp.pc_description_credit")
        db.execute("DETACH DATABASE pc")
        # sqlite3_rsync expects a WAL database. Close before sending it.
        db.execute("PRAGMA journal_mode=WAL")
        snapshot_id = db.execute("SELECT id FROM edge_snapshot").fetchone()[0]
    if destination.stat().st_size >= 1_000_000_000:
        raise RuntimeError("edge snapshot reached 1 GB, refusing to upload")
    return snapshot_id


def upload_snapshot(cfg, local_db, ssh, remote_dir):
    started = time.monotonic()
    with tempfile.TemporaryDirectory(prefix="edge-sync-") as directory:
        # Keep the basename expected by the restricted SSH replica command.
        snapshot = Path(directory).resolve() / "musiclib.db"
        snapshot_id = export_snapshot(local_db, snapshot)
        size = snapshot.stat().st_size / (1024 * 1024)
        print(f"snapshot: {size:.1f} MiB built in {time.monotonic() - started:.1f}s")
        command = sqlite3_rsync() + [
            str(snapshot), f"{ssh}:{remote_dir}/staging.db",
            "--exe", cfg.get("NRS_EDGE_RSYNC_EXE", "sqlite3_rsync"),
        ]
        if cfg.get("NRS_EDGE_SSH_COMMAND"):
            command += ["--ssh", cfg["NRS_EDGE_SSH_COMMAND"]]
        copy_started = time.monotonic()
        rsync = subprocess.run(command, stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True)
        for line in rsync.stdout.splitlines():
            print(f"  {line}")
        if rsync.returncode:
            raise RuntimeError(f"sqlite3_rsync exited with {rsync.returncode}")
        print(f"snapshot: copied in {time.monotonic() - copy_started:.1f}s")
        return snapshot_id


def main():
    cfg = config()
    edge = cfg.get("NRS_EDGE_URL", "").rstrip("/")
    ssh = cfg.get("NRS_EDGE_SSH", "")
    if not edge or not ssh:
        print(f"no edge configured (set NRS_EDGE_URL and NRS_EDGE_SSH, or write {CONFIG})")
        return 3
    remote_dir = cfg.get("NRS_EDGE_DIR", "/var/lib/musiclib-edge").rstrip("/")
    local_db = Path(cfg.get("NRS_MUSIC_DB", Path.home() / ".local/share/musiclib-rs/musiclib.db")).expanduser()
    started = time.monotonic()
    problems = []

    # 1. The edge's edits, applied here first: the copy pushed next carries
    # their result back, and tells the edge which ones are settled.
    outbox = http("GET", f"{edge}/api/edge/ops", timeout=30)
    if outbox.get("snapshot_version") != SNAPSHOT_VERSION:
        raise RuntimeError(f"update musiclib-edge on the VPS to support snapshot v{SNAPSHOT_VERSION} before syncing")
    # Sent even when empty: it also tells the PC which edge the snapshot is
    # for, so a new edge doesn't get an earlier one's row ids.
    ops = outbox["ops"]
    applied_through = None
    result = http("POST", f"{MUSIC}/api/edge/apply", {"epoch": outbox["epoch"], "ops": ops}, timeout=600)
    if ops:
        print(f"edits: {result['applied']} applied, {result['skipped']} already applied, "
              f"{len(result['rejected'])} rejected (watermark {result['watermark']})")
        applied_through = result["watermark"]
        for rejected in result["rejected"]:
            print(f"  rejected #{rejected['seq']}: {rejected['error']}")
        if result.get("stopped"):
            # The rest stay in the edge's outbox for the next sync.
            problems.append(f"applying stopped: {result['stopped']}")
    else:
        print("edits: none")

    # 2. Export only player data, including the applied watermark.
    snapshot_id = upload_snapshot(cfg, local_db, ssh, remote_dir)

    # 3. Serve it, with what lives outside the DB.
    pool = None
    try:
        answer = http("GET", f"{MUSIC}/api/library/nrs-pool", timeout=300)
        if answer.get("available"):
            pool = answer["pool"]
        else:
            print(f"NRS pool unavailable ({answer.get('error')}); the edge keeps its last one")
    except (RuntimeError, OSError) as error:
        print(f"NRS pool unavailable ({error}); the edge keeps its last one")
    profiles = http("GET", f"{MUSIC}/api/recommend/profiles")
    swap = http("POST", f"{edge}/api/edge/swap", {
        "snapshot_id": snapshot_id, "nrs_pool": pool, "recommend_profiles": profiles,
    }, timeout=600)
    print(f"edge: serving the new copy ({swap['settled']} edit(s) settled, "
          f"{swap['pending']} still pending, swap {swap['seconds']:.1f}s)")
    if applied_through is not None and swap["watermark"] < applied_through:
        # sqlite3_rsync can fail on the remote side and still exit 0.
        problems.append(f"the edge's new copy predates the edits applied here "
                        f"(watermark {swap['watermark']} < {applied_through}): "
                        "the library copy didn't arrive")
    if swap.get("pending_failed"):
        problems.append(f"edits that didn't apply to the new copy: {swap['pending_failed']}")

    print(f"done in {time.monotonic() - started:.0f}s")
    if problems:
        for problem in problems:
            print(f"problem: {problem}")
        return 1
    return 0


if __name__ == "__main__":
    try:
        sys.exit(main())
    except (RuntimeError, OSError, KeyError, ValueError, sqlite3.Error) as error:
        print(f"edge sync failed: {error}")
        sys.exit(1)
