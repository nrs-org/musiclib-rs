#!/usr/bin/env bash
# Look after the Soloist daemon on the edge VPS (docs/radio.md,
# "One Soloist for the PC and the edge"). Uses the same SSH config as
# ./deploy-edge.
#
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
ws=${SOLOIST_WS:-100.125.208.110:9090}
name=${SOLOIST_NAME:-vps-soloist}
key_file=${SOLOIST_KEY_FILE:-$HOME/.config/soloist/api-key}
root=/opt/soloist       # GC root of the running build on the VPS
data=/var/lib/soloist   # its data directory on the VPS
unit=soloist.service

usage() { echo "Usage: $0 status|update|reauth" >&2; exit 2; }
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

status() {
  echo "== VPS service"
  remote "systemctl is-active $unit; $root/bin/soloist -V 2>&1 | head -2" || true
  echo "== login (soloist ctl status)"
  remote "$root/bin/soloist ctl -w $ws status" || echo "(daemon not reachable)"
}

update() {
  local pkg=${SOLOIST_PKG:-}
  if [[ -z $pkg ]]; then
    echo "Building the current nixpkgs#soloist…"
    pkg=$(nix build nixpkgs#soloist --no-link --print-out-paths)
  fi
  [[ $pkg =~ ^/nix/store/[a-z0-9]{32}-soloist-[0-9.]+$ && -x $pkg/bin/soloist ]] \
    || { echo "Not a Soloist store path: $pkg" >&2; exit 1; }
  echo "Deploying $pkg ($("$pkg/bin/soloist" -V 2>&1 | head -2 | tr '\n' ' '))"
  # The VPS fetches the dependencies itself; only Soloist is sent from here.
  nix path-info -r "$pkg" | grep -v -- '-soloist-' \
    | remote 'xargs -r -n1 nix-store --realise >/dev/null || true'
  NIX_SSHOPTS="-F $config -S $socket" nix copy --no-check-sigs --substitute-on-destination \
    --to "ssh://$host?remote-program=sudo%20-n%20nix-store" "$pkg"
  remote "sudo -n nix-store --realise $pkg --add-root $root >/dev/null && sudo -n systemctl restart $unit"
  sleep 5
  status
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
  status) status ;;
  update) update ;;
  reauth) reauth ;;
  *) usage ;;
esac
