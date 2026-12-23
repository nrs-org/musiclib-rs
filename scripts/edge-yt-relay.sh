#!/usr/bin/env bash
# Look after the ytmusicapi helper on the edge VPS, whose YouTube requests
# leave from a phone (docs/plan-yt-relay.md). Uses the same SSH config as
# ./deploy-edge and sits beside scripts/edge-soloist.sh.
#
#   scripts/edge-yt-relay.sh setup           once: run the helper as a service
#                                            and point the edge at it
#   scripts/edge-yt-relay.sh status          is it running, is a phone connected
#   scripts/edge-yt-relay.sh update          copy this checkout's helper to the
#                                            VPS and restart
#   scripts/edge-yt-relay.sh cookies [FILE]  put a YouTube cookies.txt on the VPS
#                                            (default: this PC's helper copy)
#
# The cookies are a separate login from the PC's once they diverge (Google
# rotates them on each side): copy a fresh one with "cookies" after signing in
# again on the PC, rather than syncing the files.
set -euo pipefail
cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.."

config="${XDG_CONFIG_HOME:-$HOME/.config}/musiclib-rs/deploy.ssh"
host=musiclib-deploy
root=/opt/ytmusicapi-server        # GC root of the running build on the VPS
data=/var/lib/ytmusicapi           # its cookies and auth file
unit=ytmusicapi-server.service
helper_port=9001                   # loopback only
edge=http://127.0.0.1:4610         # the edge's listen address

usage() { echo "Usage: $0 setup|status|update|cookies [FILE]" >&2; exit 2; }
[[ $# -ge 1 ]] || usage
[[ -r "$config" ]] || { echo "Set up $config first (docs/plan-edge-server.md)." >&2; exit 1; }

work=$(mktemp -d /tmp/edge-yt-relay.XXXXXXXX)
socket=$work/ssh
ssh_options=(-F "$config" -S "$socket" -o ConnectTimeout=15)
cleanup() {
  [[ -S "$socket" ]] && ssh "${ssh_options[@]}" -O exit "$host" >/dev/null 2>&1 || true
  rm -rf -- "$work"
}
trap cleanup EXIT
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
  remote "systemctl is-active $unit" || true
  echo "== helper (account status, as the helper sees it)"
  remote "curl -fsS --max-time 10 http://127.0.0.1:$helper_port/account" || echo "(helper not reachable)"
  echo
  echo "== relay (a fetch with no phone connected answers 503 no_relay)"
  remote "curl -sS --max-time 10 -o /dev/null -w '%{http_code}\n' -X POST $edge/api/relay/fetch \
    -d '{\"method\":\"GET\",\"url\":\"https://www.youtube.com/generate_204\"}'" || true
}

# Builds the helper and pins it at $root on the edge host.
push() {
  local arch pkg
  arch=$(remote "uname -m")
  echo "Building ytmusicapi-server for $arch…"
  if [[ $arch == aarch64 ]]; then
    pkg=$(NIX_SSHOPTS="-F $config -S $socket" nix build --eval-store auto --store "ssh-ng://$host" \
      .#packages.aarch64-linux.ytmusicapi-server --no-link --print-out-paths)
  else
    pkg=$(nix build .#ytmusicapi-server --no-link --print-out-paths)
  fi
  [[ $pkg =~ ^/nix/store/[a-z0-9]{32}-ytmusicapi-server$ ]] \
    || { echo "Unexpected Nix output: $pkg" >&2; exit 1; }
  if ! remote "test -x $pkg/bin/ytmusicapi-server"; then
    nix path-info -r "$pkg" | grep -v -- '-ytmusicapi-server$' \
      | remote 'xargs -r -n1 nix-store --realise >/dev/null || true'
    NIX_SSHOPTS="-F $config -S $socket" nix copy --no-check-sigs --substitute-on-destination \
      --to "ssh://$host?remote-program=sudo%20-n%20nix-store" "$pkg"
  fi
  remote_sudo "sh -c 'mkdir -p $(dirname "$root") && /nix/var/nix/profiles/default/bin/nix-store --realise $pkg --add-root $root >/dev/null'"
}

update() {
  push
  remote_sudo "systemctl restart $unit"
  sleep 3
  status
}

cookies() {
  local file=${1:-${YOUTUBE_COOKIES_FILE:-${XDG_CONFIG_HOME:-$HOME/.config}/musiclib-rs/youtube-cookies.txt}}
  [[ -r $file ]] || { echo "No cookies file at $file." >&2; exit 1; }
  if remote "sudo -n true" 2>/dev/null; then
    remote "sudo -n install -d -m 750 -o ytmusicapi -g ytmusicapi $data && sudo -n install -m 600 -o ytmusicapi -g ytmusicapi /dev/stdin $data/youtube-cookies.txt" < "$file"
    remote "sudo -n systemctl restart $unit"
  else
    local tmp
    tmp=$(remote "mktemp /tmp/yt-cookies.XXXXXX")
    remote "chmod 600 '$tmp' && cat > '$tmp'" < "$file"
    remote_sudo "sh -c 'install -d -m 750 -o ytmusicapi -g ytmusicapi $data && install -m 600 -o ytmusicapi -g ytmusicapi \"$tmp\" $data/youtube-cookies.txt && rm -f \"$tmp\" && systemctl restart $unit'"
  fi
  echo "Copied $file to the edge host."
}

setup() {
  push
  echo "== user, data"
  remote "id ytmusicapi >/dev/null 2>&1 || sudo -n useradd --system --home-dir $data --shell /usr/sbin/nologin ytmusicapi"
  remote "sudo -n install -d -m 750 -o ytmusicapi -g ytmusicapi $data"

  echo "== service"
  remote "sudo -n tee /etc/systemd/system/$unit >/dev/null" <<UNIT
[Unit]
Description=ytmusicapi helper for musiclib (YouTube requests relayed through the phone)
After=network-online.target musiclib-edge.service
Wants=network-online.target

[Service]
User=ytmusicapi
Environment=HOST=127.0.0.1
Environment=PORT=$helper_port
Environment=YT_RELAY_URL=$edge/api/relay/fetch
Environment=YOUTUBE_COOKIES_FILE=$data/youtube-cookies.txt
Environment=YTMUSIC_AUTH_FILE=$data/ytmusic-auth.json
Environment=XDG_CONFIG_HOME=$data
ExecStart=$root/bin/ytmusicapi-server
Restart=on-failure
RestartSec=5
ProtectSystem=strict
ReadWritePaths=$data
PrivateTmp=true
NoNewPrivileges=true

[Install]
WantedBy=multi-user.target
UNIT
  remote "sudo -n install -d /etc/systemd/system/musiclib-edge.service.d && sudo -n tee /etc/systemd/system/musiclib-edge.service.d/ytmusicapi.conf >/dev/null" <<CONF
[Service]
Environment=YTMUSICAPI_SERVER_URL=http://127.0.0.1:$helper_port
CONF
  remote "sudo -n systemctl daemon-reload && sudo -n systemctl enable --now $unit"
  sleep 3
  status
  echo
  echo "Next: scripts/edge-yt-relay.sh cookies (for the account), then ./deploy-edge"
  echo "(the radio routes and the relay are in the new build; the edge reads YTMUSICAPI_SERVER_URL when it restarts)."
}

case $1 in
  setup) setup ;;
  status) status ;;
  update) update ;;
  cookies) cookies "${2:-}" ;;
  *) usage ;;
esac
