#!/bin/bash
# Log in to the desktop by itself after a reboot, and lock it straight away.
#
# Without this, a rebooted Spark waits at the login screen, and spark-monitor has no desktop
# to show until someone types the password at the Spark itself. With it, the desktop starts,
# locks at once (so the monitor at home shows a lock screen), and you unlock it from your
# phone or Mac with spark-monitor's Unlock button.
#
#   ./autologin.sh on       turn it on (asks for your password: it edits /etc/gdm3/custom.conf)
#   ./autologin.sh off      back to the login screen
#   ./autologin.sh status
#
# One catch: GNOME's keyring is unlocked by the login password. Logged in automatically, it
# stays locked, so an app that keeps passwords there (Chrome, some Wi-Fi setups) may ask for
# your password once after a reboot.
set -euo pipefail
CONF=/etc/gdm3/custom.conf
LOCK_ENTRY="$HOME/.config/autostart/spark-monitor-lock.desktop"
USER_NAME=$(id -un)
SUDO="sudo"
[ -n "${SUDO_ASKPASS:-}" ] && SUDO="sudo -A"

status() {
  if grep -qiE '^\s*AutomaticLoginEnable\s*=\s*true' "$CONF" 2>/dev/null; then
    echo "Automatic login: on (user $(grep -iE '^\s*AutomaticLogin\s*=' "$CONF" | cut -d= -f2 | tr -d ' '))"
  else
    echo "Automatic login: off (a rebooted Spark waits at the login screen)"
  fi
  [ -f "$LOCK_ENTRY" ] && echo "Lock right after logging in: on" || echo "Lock right after logging in: off"
}

# Set or clear the two keys in the [daemon] section, keeping everything else as it is.
edit() {
  local enable=$1
  $SUDO cp -n "$CONF" "$CONF.before-spark-monitor" 2>/dev/null || true
  $SUDO python3 - "$CONF" "$enable" "$USER_NAME" <<'PY'
import sys, re
path, enable, user = sys.argv[1], sys.argv[2] == "on", sys.argv[3]
lines = open(path).read().splitlines()
out, in_daemon, done = [], False, False
def ours():
    return [f"AutomaticLoginEnable={'true' if enable else 'false'}"] + ([f"AutomaticLogin={user}"] if enable else [])
for l in lines:
    s = l.strip()
    if s.startswith("["):
        if in_daemon and not done:
            out += ours(); done = True
        in_daemon = s.lower() == "[daemon]"
        out.append(l); continue
    if in_daemon and re.match(r"#?\s*AutomaticLogin(Enable)?\s*=", s):
        continue
    out.append(l)
if not done:
    if not in_daemon:
        out.append("[daemon]")
    out += ours()
open(path, "w").write("\n".join(out) + "\n")
PY
}

case "${1:-status}" in
  on)
    edit on
    mkdir -p "$(dirname "$LOCK_ENTRY")"
    cat > "$LOCK_ENTRY" <<DESK
[Desktop Entry]
Type=Application
Name=Lock after automatic login (spark-monitor)
Exec=sh -c 'sleep 6; loginctl lock-session'
X-GNOME-Autostart-Phase=Applications
NoDisplay=true
DESK
    status
    echo "From the next reboot on, the desktop logs in by itself and locks at once."
    ;;
  off)
    edit off
    rm -f "$LOCK_ENTRY"
    status
    ;;
  status) status ;;
  *) echo "usage: $0 on|off|status"; exit 2 ;;
esac
