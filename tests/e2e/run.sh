#!/bin/bash
# End-to-end tests: a real spark-monitor against a virtual screen, driven by headless Chrome.
#
# Nothing here touches the real desktop: the server sees its own X display (Xvfb), its own HOME,
# and stand-ins for xrandr, gsettings, loginctl, systemctl and gnome-session-inhibit (fakebin/),
# so phone mode, locking and the memory cap are only recorded. Alerts go to a stand-in ntfy, and
# Seedreel's engine is a stand-in on a port of its own (seedreel.mjs).
#
#   tests/e2e/run.sh            all of it (about 2 minutes)
#   tests/e2e/run.sh api page   only some
#
# Needs: Xvfb, google-chrome (or chromium), node 22+, python3; openbox and dbus-daemon for "phone";
# xmessage (x11-utils) for "more".
set -uo pipefail
HERE=$(cd "$(dirname "$0")" && pwd)
ROOT=$(cd "$HERE/../.." && pwd)
BIN="$ROOT/target/release/spark-monitor"
[ -x "$BIN" ] || { echo "build first: cargo build --release"; exit 2; }
CHROME=$(command -v google-chrome || command -v chromium || command -v chromium-browser) || { echo "needs Chrome"; exit 2; }

# A short path: Chrome refuses long socket paths.
export E2E_DIR=$(mktemp -d /tmp/sm-e2e.XXXXXX)
free_port() { python3 -c 'import socket; s=socket.socket(); s.bind(("127.0.0.1",0)); print(s.getsockname()[1])'; }
export E2E_PORT=$(free_port) E2E_CDP=$(free_port) E2E_TOKEN=e2e-$(head -c8 /dev/urandom | od -An -tx1 | tr -d ' \n')
export E2E_URL="http://127.0.0.1:$E2E_PORT"
NTFY_PORT=$(free_port)
# Seedreel's engine: a port of its own, where only the "seedreel" suite's stand-in listens (never the real engine).
export E2E_ENGINE_PORT=$(free_port)
DISP=$(for n in $(seq 90 119); do [ -e /tmp/.X11-unix/X$n ] || [ -e /tmp/.X$n-lock ] || { echo $n; break; }; done)
PIDS=()
cleanup() {
  # the server first (it stops its phone screen), then the rest: only what this script started
  [ -n "${SRV:-}" ] && kill "$SRV" 2>/dev/null && for _ in $(seq 30); do kill -0 "$SRV" 2>/dev/null || break; sleep 0.1; done
  for p in "${PIDS[@]}"; do kill "$p" 2>/dev/null; done
  wait 2>/dev/null
  [ -n "${KEEP:-}" ] && echo "kept $E2E_DIR" || rm -rf "$E2E_DIR"
}
trap cleanup EXIT

mkdir -p "$E2E_DIR/home/.spark-deck" "$E2E_DIR/doctor"
echo "{\"ntfy\":{\"server\":\"http://127.0.0.1:$NTFY_PORT\",\"topic\":\"e2e\",\"gpuAlerts\":true}}" > "$E2E_DIR/home/.spark-deck/config.json"

Xvfb :$DISP -screen 0 1920x1080x24 -nolisten tcp > "$E2E_DIR/xvfb.log" 2>&1 & PIDS+=($!)
python3 "$HERE/ntfy.py" "$NTFY_PORT" & PIDS+=($!)
for _ in $(seq 50); do [ -e /tmp/.X11-unix/X$DISP ] && break; sleep 0.1; done
# Something on the screen to look at: a counter that stops after 15 s, and a box that changes when told.
DISPLAY=:$DISP "$CHROME" --user-data-dir="$E2E_DIR/chx" --no-first-run --no-default-browser-check --window-position=0,0 \
  --window-size=1920,1080 --app="file://$HERE/target.html" > "$E2E_DIR/target.log" 2>&1 & PIDS+=($!)
"$CHROME" --headless=new --remote-debugging-port=$E2E_CDP --user-data-dir="$E2E_DIR/chc" --no-first-run about:blank \
  > "$E2E_DIR/client.log" 2>&1 & PIDS+=($!)

# SHELL: the rescue shell's login shell (a fresh HOME would start zsh's first-run questions).
env -u XAUTHORITY -u DBUS_SESSION_BUS_ADDRESS HOME="$E2E_DIR/home" PATH="$HERE/fakebin:$PATH" DISPLAY=:$DISP SHELL=/bin/bash \
  SPARK_MONITOR_URL="$E2E_URL" SEEDREEL_ENGINE_PORT="$E2E_ENGINE_PORT" SPARK_MONITOR_TEST_DOCTOR="$E2E_DIR/doctor" "$BIN" --listen 127.0.0.1:$E2E_PORT --token "$E2E_TOKEN" > "$E2E_DIR/server.log" 2>&1 &
SRV=$!
for _ in $(seq 50); do curl -s -o /dev/null "$E2E_URL/" && break; sleep 0.1; done
sleep 3   # the target window and the first replay picture

export HOME_E2E="$E2E_DIR/home" E2E_DISPLAY=":$DISP"
SUITES=("${@:-api page draw doctor extras more phone seedreel audio music}")
[ $# -eq 0 ] && SUITES=(api page draw doctor extras more phone seedreel audio music)
FAILED=0
for s in "${SUITES[@]}"; do
  echo "== $s"
  ( cd "$HERE" && HOME="$E2E_DIR/home" node "$s.mjs" ) || FAILED=1
done
if [ $FAILED -ne 0 ]; then echo "--- server log"; tail -30 "$E2E_DIR/server.log"; fi
grep -q "panicked" "$E2E_DIR/server.log" && { echo "the server panicked"; FAILED=1; }
exit $FAILED
