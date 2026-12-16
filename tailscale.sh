#!/usr/bin/env bash
# Reach spark-monitor from anywhere through Tailscale, at
#   https://<machine>.<tailnet>.ts.net:7070
# with a real certificate, so video mode, sound and the clipboard work (browsers allow them
# only on https or localhost). Only devices on your tailnet can connect, and spark-monitor
# accepts only devices signed in to the Spark owner's own Tailscale account, plus the token.
#   ./tailscale.sh         turn on
#   ./tailscale.sh --off   turn off (localhost and the SSH tunnel keep working)
set -euo pipefail
PORT="${PORT:-7070}"
BIN="$HOME/.local/bin/spark-monitor"
[[ -x "$BIN" ]] || BIN="$(dirname "$0")/target/release/spark-monitor"

command -v tailscale >/dev/null || { echo "Tailscale is not installed: https://tailscale.com/download"; exit 1; }

if [[ "${1:-}" == "--off" ]]; then
  tailscale serve --https="$PORT" off
  echo "spark-monitor is no longer published on your tailnet."
  exit 0
fi

DOMAINS="$(tailscale status --json | python3 -c 'import json,sys; print(json.load(sys.stdin).get("CertDomains") or "")')"
if [[ -z "$DOMAINS" ]]; then
  cat <<MSG
HTTPS certificates are not enabled for your tailnet yet. One-time setup:
  1. Open https://login.tailscale.com/admin/dns
  2. Make sure MagicDNS is on, then click "Enable HTTPS" under HTTPS Certificates.
  3. Run this script again.
MSG
  exit 1
fi

ERR="$(mktemp)"; trap 'rm -f "$ERR"' EXIT
if ! tailscale serve --bg --https="$PORT" "http://127.0.0.1:$PORT" >/dev/null 2>"$ERR"; then
  if grep -qi "access denied\|operator" "$ERR"; then
    echo "Tailscale needs permission for your user once:  sudo tailscale set --operator=$USER"
    echo "Then run this script again."
  else
    cat "$ERR"
  fi
  exit 1
fi

echo "spark-monitor is on your tailnet (tailnet only, not the public internet)."
echo
echo "Open on any of your devices with Tailscale on:"
"$BIN" --print-url --listen "127.0.0.1:$PORT" | grep '^https://' || echo "  https://${DOMAINS%%,*}:$PORT"
echo
echo "On a phone: open the link in Chrome or Safari, then 'Add to Home screen'."
echo "Turn off with: $0 --off"
