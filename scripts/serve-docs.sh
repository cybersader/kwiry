#!/usr/bin/env bash
set -euo pipefail

mode="${1:-local}"
port="${KWIRY_DOCS_PORT:-32190}"
repo_root="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.." && pwd)"
mount_path="/kwiry"

require_command() {
  if ! command -v "$1" >/dev/null 2>&1; then
    printf 'Missing required command: %s\n' "$1" >&2
    exit 1
  fi
}

case "$mode" in
  local|tailnet|tailscale) ;;
  unmount)
    require_command tailscale
    tailscale serve --set-path="$mount_path" off
    printf 'Removed the Tailscale Serve mount at %s.\n' "$mount_path"
    exit
    ;;
  *)
    printf 'Usage: %s {local|tailnet|tailscale|unmount}\n' "$0" >&2
    exit 2
    ;;
esac

require_command miniserve
require_command python3
require_command git
cd -- "$repo_root"

interfaces=(--interfaces 127.0.0.1)
if [[ "$mode" != local ]]; then
  require_command tailscale
  status="$(tailscale status --self --json)"
  dns_name="$(python3 -I -c 'import json,sys; print(json.load(sys.stdin)["Self"]["DNSName"].rstrip("."))' <<< "$status")"
  if [[ "$mode" == tailnet ]]; then
    addresses="$(python3 -I -c '
import ipaddress,json,sys
networks = [ipaddress.ip_network("100.64.0.0/10"), ipaddress.ip_network("fd7a:115c:a1e0::/48")]
addresses = []
for raw in json.load(sys.stdin)["Self"].get("TailscaleIPs", []):
    address = ipaddress.ip_address(raw)
    if any(address.version == net.version and address in net for net in networks):
        addresses.append(str(address))
if not addresses:
    sys.exit("No valid Tailscale address; refusing to serve docs")
print("\n".join(dict.fromkeys(addresses)))
' <<< "$status")"
    interfaces=()
    while IFS= read -r address; do
      interfaces+=(--interfaces "$address")
    done <<< "$addresses"
  fi
fi

export_dir=""
server_pid=""
mounted=false
cleanup() {
  if [[ "$mounted" == true ]]; then
    tailscale serve --set-path="$mount_path" off >/dev/null 2>&1 || true
  fi
  if [[ -n "$server_pid" ]]; then
    kill "$server_pid" >/dev/null 2>&1 || true
    wait "$server_pid" 2>/dev/null || true
  fi
  if [[ -n "$export_dir" ]]; then
    python3 -I "$repo_root/scripts/export-docs.py" clean "$export_dir"
  fi
}
trap cleanup EXIT
trap 'exit 130' INT
trap 'exit 143' TERM
export_dir="$(mktemp -d "${TMPDIR:-/tmp}/kwiry-docs.XXXXXXXX")"
python3 -I "$repo_root/scripts/export-docs.py" export "$export_dir"

miniserve "${interfaces[@]}" --port "$port" --readme "$export_dir" &
server_pid=$!

case "$mode" in
  local)
    printf 'Kwiry docs: http://127.0.0.1:%s/\n' "$port"
    ;;
  tailnet)
    printf 'Kwiry docs (tailnet): http://%s:%s/\n' "$dns_name" "$port"
    ;;
  tailscale)
    ready=false
    for _ in {1..50}; do
      if (exec 3<>"/dev/tcp/127.0.0.1/$port") 2>/dev/null; then
        ready=true
        break
      fi
      if ! kill -0 "$server_pid" 2>/dev/null; then
        wait "$server_pid"
        exit 1
      fi
      sleep 0.1
    done
    if [[ "$ready" != true ]]; then
      printf 'Docs server did not become ready on port %s.\n' "$port" >&2
      exit 1
    fi
    mounted=true
    tailscale serve --bg --set-path="$mount_path" "http://127.0.0.1:$port"
    printf 'Kwiry docs (tailnet HTTPS): https://%s%s/\n' "$dns_name" "$mount_path"
    printf 'Logo review: https://%s%s/docs/logo/kwiry-preview.html\n' "$dns_name" "$mount_path"
    printf 'Press Ctrl+C to stop the server and remove only the %s mount.\n' "$mount_path"
    ;;
esac

wait "$server_pid"
