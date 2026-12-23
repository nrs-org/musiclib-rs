"""Run over SSH on the Debian VPS. Only nix-store and systemctl need sudo."""

import fcntl
import json
import os
from pathlib import Path
import shutil
import signal
import subprocess
import sys
import time
import urllib.request


CURRENT = Path("/opt/musiclib-edge")
PREVIOUS = Path("/opt/musiclib-edge.previous")
SERVICE = "musiclib-edge.service"
LOCAL = urllib.request.build_opener(urllib.request.ProxyHandler({}))


def root_prefix():
    return [] if os.geteuid() == 0 else ["sudo", "-n"]


def nix_store_bin():
    return shutil.which("nix-store") or "/nix/var/nix/profiles/default/bin/nix-store"


def installed(root):
    if not root.is_symlink():
        raise RuntimeError(f"Expected an existing Nix symlink at {root}")
    return root.resolve(strict=True)


def pin(root, package):
    subprocess.run(root_prefix() + [nix_store_bin(), "--realise", str(package),
                    "--add-root", str(root)], check=True, stdout=subprocess.DEVNULL)
    if installed(root) != package:
        raise RuntimeError(f"{root} did not switch to {package}")


def status(name):
    with LOCAL.open(f"http://127.0.0.1:4610/api/{name}/status", timeout=2) as response:
        return json.load(response)


def healthy(check_spotify):
    try:
        edge = status("edge")
        return (edge.get("server") == "edge" and bool(edge.get("snapshot"))
                and edge.get("discord_sdk") is True
                and status("discord").get("available") is True
                and "connected" in status("lastfm")
                and (not check_spotify or "client_id" in status("spotify")))
    except (OSError, ValueError):
        return False


def restart(check_spotify):
    subprocess.run(root_prefix() + ["systemctl", "restart", SERVICE], check=True)
    deadline = time.monotonic() + 45
    while not healthy(check_spotify):
        if time.monotonic() >= deadline:
            raise RuntimeError("Player health check timed out")
        time.sleep(1)


def activate(request):
    rollback = request == "--rollback"
    target = installed(PREVIOUS) if rollback else Path(request)
    current = installed(CURRENT)
    for path in (target, current):
        if path.parent != Path("/nix/store") or not (path / "bin/musiclib-edge").is_file():
            raise RuntimeError(f"Invalid edge installation at {path}")
    if target == current and healthy(not rollback):
        print("Already running a healthy build. No restart needed.")
        return
    if target != current:
        # Keep the known installation alive across the switch and any GC.
        pin(PREVIOUS, current)
    try:
        pin(CURRENT, target)
        restart(not rollback)
    except Exception as failure:
        if target == current:
            raise
        try:
            pin(CURRENT, current)
            restart(False)
        except Exception as recovery:
            raise RuntimeError(f"{failure}. Recovery of {current} also failed: {recovery}") from recovery
        raise RuntimeError(f"{failure}. Restored {current} and verified player health.") from failure
    print(f"Edge healthy with library loaded. Active build: {target}")


if __name__ == "__main__":
    # A dropped terminal should not interrupt a switch or its recovery.
    signal.signal(signal.SIGHUP, signal.SIG_IGN)
    try:
        with (Path.home() / ".musiclib-deploy.lock").open("a") as lock:
            fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
            activate(sys.argv[1])
    except BlockingIOError:
        sys.exit("Another edge deployment is running.")
    except (OSError, RuntimeError, subprocess.CalledProcessError) as error:
        sys.exit(str(error))
