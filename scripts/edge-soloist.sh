#!/usr/bin/env bash
# Look after the Soloist daemon on the edge VPS (docs/radio.md,
# "One Soloist for the PC and the edge"). Uses the same SSH config as
# ./deploy-edge.
#
#   scripts/edge-soloist.sh setup    once: make the VPS run Soloist as a service
#   scripts/edge-soloist.sh status   is it running and logged in, which build
#   scripts/edge-soloist.sh update   copy this PC's Soloist build to the VPS
#                                    and restart (builds last 90 days)
#   scripts/edge-soloist.sh reauth   pair again on this PC and move the login
#                                    to the VPS (after Spotify signs it out)
#
# Settings (environment, all optional):
#   SOLOIST_PKG    store path to deploy (default: nixpkgs#soloist)
#   SOLOIST_WS     the daemon's ADDR:PORT on the tailnet
#   SOLOIST_NAME   device name shown in Spotify apps
#   SOLOIST_KEY_FILE  the API key on this PC (default ~/.config/soloist/api-key)
set -euo pipefail

config="${XDG_CONFIG_HOME:-$HOME/.config}/musiclib-rs/deploy.ssh"
host=musiclib-deploy
ws=${SOLOIST_WS:-100.120.163.9:9090}
name=${SOLOIST_NAME:-fraude-soloist}
key_file=${SOLOIST_KEY_FILE:-$HOME/.config/soloist/api-key}
root=/opt/soloist       # GC root of the running build on the edge host
data=/var/lib/soloist   # its data directory on the edge host
unit=soloist.service

usage() { echo "Usage: $0 setup|status|update|reauth" >&2; exit 2; }
[[ $# -eq 1 ]] || usage
[[ -r "$config" ]] || { echo "Set up $config first (docs/plan-edge-server.md)." >&2; exit 1; }

work=$(mktemp -d /tmp/edge-soloist.XXXXXXXX)
socket=$work/ssh
ssh_options=(-F "$config" -S "$socket" -o ConnectTimeout=15)
cleanup() {
  [[ -S "$socket" ]] && ssh "${ssh_options[@]}" -O exit "$host" >/dev/null 2>&1 || true
  rm -rf -- "$work"
}
trap cleanup EXIT
# One connection, so the key passphrase is asked once.
ssh "${ssh_options[@]}" -o ControlPersist=300 -MNf "$host"
remote() { ssh "${ssh_options[@]}" -o BatchMode=yes -T "$host" "$@"; }
remote_sudo() {
  if remote "sudo -n true" 2>/dev/null; then
    remote "sudo -n $*"
  else
    ssh "${ssh_options[@]}" -t "$host" "sudo $*"
  fi
}

status() {
  echo "== Edge service"
  remote "systemctl is-active $unit; $root/bin/soloist -V 2>&1 | head -2" || true
  echo "== login (soloist ctl status)"
  remote "$root/bin/soloist ctl -w $ws status" || echo "(daemon not reachable)"
}

# Puts `$1` (a Soloist store path) on the edge host and pins it at $root.
push_pkg() {
  local pkg=$1
  [[ $pkg =~ ^/nix/store/[a-z0-9]{32}-soloist-[0-9.]+$ ]] \
    || { echo "Not a Soloist store path: $pkg" >&2; exit 1; }
  echo "Deploying $pkg"
  if ! remote "test -x $pkg/bin/soloist"; then
    nix path-info -r "$pkg" | grep -v -- '-soloist-' \
      | remote 'xargs -r -n1 nix-store --realise >/dev/null || true'
    NIX_SSHOPTS="-F $config -S $socket" nix copy --no-check-sigs --substitute-on-destination \
      --to "ssh://$host?remote-program=sudo%20-n%20nix-store" "$pkg"
  fi
  remote_sudo "sh -c 'mkdir -p $(dirname "$root") && /nix/var/nix/profiles/default/bin/nix-store --realise $pkg --add-root $root >/dev/null'"
}

update() {
  local pkg=${SOLOIST_PKG:-}
  if [[ -z $pkg ]]; then
    local arch
    arch=$(remote "uname -m")
    echo "Building the current nixpkgs#soloist for $arch…"
    if [[ $arch == aarch64 ]]; then
      pkg=$(NIXPKGS_ALLOW_UNFREE=1 NIX_SSHOPTS="-F $config -S $socket" nix build --impure \
        --eval-store auto --store "ssh-ng://$host" \
        nixpkgs#legacyPackages.aarch64-linux.soloist --no-link --print-out-paths)
    else
      pkg=$(NIXPKGS_ALLOW_UNFREE=1 nix build --impure nixpkgs#soloist --no-link --print-out-paths)
    fi
  fi
  push_pkg "$pkg"
  remote_sudo "systemctl restart $unit"
  sleep 5
  status
}

# Once: pin the build, run it as a system service with its own user, move the
# login a hand-started daemon already holds, and point the edge at it.
setup() {
  [[ -r $key_file ]] || { echo "No API key at $key_file." >&2; exit 1; }
  local pkg=${SOLOIST_PKG:-}
  [[ -n $pkg ]] || pkg=$(dirname "$(dirname "$(readlink -f "$(command -v soloist)")")")
  local ip=${ws%:*}
  remote "tailscale ip -4" | grep -qx "$ip" \
    || { echo "The VPS's tailnet address is not $ip (set SOLOIST_WS=ADDR:PORT)." >&2; exit 1; }
  push_pkg "$pkg"

  echo "== user, key, data"
  remote "id soloist >/dev/null 2>&1 || sudo -n useradd --system --home-dir $data --shell /usr/sbin/nologin soloist"
  remote "sudo -n install -d -m 755 /etc/soloist && sudo -n install -m 600 -o soloist -g soloist /dev/stdin /etc/soloist/api-key" < "$key_file"
  # A daemon started by hand holds the login: stop it, take its directory.
  remote "pkill -f '[s]oloist.*--ws' || true"
  sleep 2
  remote "if [ ! -e $data/cache ] && [ -d \$HOME/soloist-edge/cache ]; then
      sudo -n mkdir -p $data && sudo -n cp -a \$HOME/soloist-edge/. $data/ &&
      sudo -n rm -rf $data/crashpad $data/.lock $data/ws.addr $data/ws.port;
    fi; sudo -n mkdir -p $data && sudo -n chown -R soloist: $data"

  echo "== service"
  remote "sudo -n tee /etc/systemd/system/$unit >/dev/null" <<UNIT
[Unit]
Description=Spotify Soloist (radio source for the edge)
After=network-online.target tailscaled.service
Wants=network-online.target

[Service]
User=soloist
StateDirectory=soloist
ProtectProc=invisible
ExecStart=/bin/sh -c 'exec $root/bin/soloist --api-key "\$(cat /etc/soloist/api-key)" --device-name $name --data-dir $data --ws $ws'
Restart=on-failure
RestartSec=5
# 10 = expired build (90 days): restarting cannot help.
RestartPreventExitStatus=10

[Install]
WantedBy=multi-user.target
UNIT
  remote "sudo -n install -d /etc/systemd/system/musiclib-edge.service.d && sudo -n tee /etc/systemd/system/musiclib-edge.service.d/soloist.conf >/dev/null" <<CONF
[Service]
Environment=SOLOIST_BIN=$root/bin/soloist
Environment=SOLOIST_WS=$ws
CONF
  remote "sudo -n systemctl daemon-reload && sudo -n systemctl enable --now $unit"
  sleep 5
  status
  echo
  echo "The edge reads SOLOIST_* when it next restarts: run ./deploy-edge (the radio route is in the new build)."
}

reauth() {
  [[ -r $key_file ]] || { echo "No API key at $key_file." >&2; exit 1; }
  command -v soloist >/dev/null || { echo "soloist is not on this PC's PATH." >&2; exit 1; }
  if systemctl --user is-active --quiet soloist 2>/dev/null; then
    echo "This PC's own soloist.service is running: stop it first (two daemons, one login)." >&2
    exit 1
  fi
  local dir; dir=$(mktemp -d "$HOME/.soloist-pair.XXXXXX")
  echo "Pairing mode. In a Spotify app on this LAN, pick \"$name\" in the device list."
  echo "Ctrl-C here if it never appears. It exits by itself once you are logged in."
  soloist -n "$name" -k "$(cat "$key_file")" -D "$dir" --pair
  [[ -d $dir/cache ]] || { echo "No session was stored in $dir." >&2; exit 1; }
  echo "Copying the login to the VPS…"
  rsync -a --exclude crashpad --exclude .lock --exclude 'ws.*' \
    -e "ssh -F $config -S $socket" --rsync-path='sudo -n rsync' "$dir/" "$host:$data/"
  remote "sudo -n chown -R soloist: $data && sudo -n systemctl restart $unit"
  rm -rf -- "$dir"
  sleep 5
  status
}

case $1 in
  setup) setup ;;
  status) status ;;
  update) update ;;
  reauth) reauth ;;
  *) usage ;;
esac
