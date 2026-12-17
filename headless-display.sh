#!/bin/bash
# Keep the Spark's screen alive when the HDMI cable is pulled or the monitor switches input.
#
# Without this, unplugging the monitor leaves the desktop with no screen: GNOME can crash
# ("Oh no! Something has gone wrong") and spark-monitor has nothing to show. With it, the
# NVIDIA driver always treats the HDMI output as connected to the monitor whose identity
# (EDID) was saved while it was plugged in, so the desktop stays at 1920x1080 either way.
#
#   ./headless-display.sh on       turn it on (asks for your password: edits /etc/X11/xorg.conf)
#   ./headless-display.sh off      back to the driver's normal monitor detection
#   ./headless-display.sh status
#
# Takes effect the next time the desktop starts: reboot, or `sudo systemctl restart gdm3`
# (automatic login logs you straight back in). If the desktop ever fails to start after
# turning it on, SSH in and run `./headless-display.sh off` then restart gdm3.
#
# Save the EDID first, while the monitor is plugged in and showing the Spark:
#   ./headless-display.sh save-edid
set -euo pipefail
CONF=/etc/X11/xorg.conf
OUTPUT=${OUTPUT:-DFP-0}                 # the driver's name for HDMI-0 (see the Xorg log)
XRANDR_OUTPUT=${XRANDR_OUTPUT:-HDMI-0}
EDID_SAVED="$HOME/.config/spark-monitor/hdmi-edid.bin"
EDID_SYSTEM=/etc/X11/spark-monitor-edid.bin
# A pop-up asks for the password when a desktop is up; over plain SSH, sudo asks in the terminal.
SUDO="sudo"
[ -n "${SUDO_ASKPASS:-}" ] && [ -n "${DISPLAY:-}" ] && SUDO="sudo -A"

status() {
  if grep -qE '^\s*Option\s+"ConnectedMonitor"' "$CONF" 2>/dev/null; then
    echo "Pinned screen: on ($(grep -E 'ConnectedMonitor' "$CONF" | awk '{print $3}' | tr -d '"'))"
  else
    echo "Pinned screen: off (unplugging the monitor leaves the desktop with no screen)"
  fi
  [ -s "$EDID_SAVED" ] && echo "Saved EDID: $EDID_SAVED ($(stat -c %s "$EDID_SAVED") bytes)" \
                       || echo "Saved EDID: none (run: $0 save-edid, with the monitor plugged in)"
}

save_edid() {
  local hex
  hex=$(DISPLAY=${DISPLAY:-:0} xrandr --props | awk -v out="$XRANDR_OUTPUT" '
    $1==out {f=1; next} f && /^[^ \t]/ {exit}
    f && /EDID:/ {e=1; next} e && /^\t\t[0-9a-f]+$/ {gsub(/\t/,""); printf "%s", $0; next} e {exit}')
  [ -n "$hex" ] || { echo "No EDID on $XRANDR_OUTPUT: is the monitor plugged in and on this input?"; exit 1; }
  mkdir -p "$(dirname "$EDID_SAVED")"
  echo "$hex" | xxd -r -p > "$EDID_SAVED"
  echo "Saved $(stat -c %s "$EDID_SAVED") bytes to $EDID_SAVED"
}

# Set or clear our two options in the nvidia Device section, keeping everything else as it is.
edit() {
  local mode=$1
  $SUDO cp -n "$CONF" "$CONF.before-spark-monitor" 2>/dev/null || true
  $SUDO python3 - "$CONF" "$mode" "$OUTPUT" "$EDID_SYSTEM" <<'PY'
import sys, re
path, mode, output, edid = sys.argv[1:]
lines = open(path).read().splitlines()
out, in_dev, added = [], False, False
ours = [f'    Option         "ConnectedMonitor" "{output}"',
        f'    Option         "CustomEDID" "{output}:{edid}"']
for l in lines:
    s = l.strip()
    if re.match(r'Section\s+"Device"', s):
        in_dev = True
    elif in_dev and s == "EndSection":
        if mode == "on" and not added:
            out += ours; added = True
        in_dev = False
    if in_dev and re.match(r'Option\s+"(ConnectedMonitor|CustomEDID)"', s):
        continue
    out.append(l)
if mode == "on" and not added:
    sys.exit("no Device section in " + path)
open(path, "w").write("\n".join(out) + "\n")
PY
}

case "${1:-status}" in
  save-edid) save_edid ;;
  on)
    size=$(stat -c %s "$EDID_SAVED" 2>/dev/null || echo 0)
    if [ "$size" -lt 128 ] || [ $((size % 128)) -ne 0 ]; then
      echo "No valid saved EDID. Plug the monitor in, switch it to the Spark, and run: $0 save-edid"; exit 1
    fi
    $SUDO install -m 644 "$EDID_SAVED" "$EDID_SYSTEM"
    edit on
    status
    echo "Restart the desktop to apply: sudo systemctl restart gdm3   (or reboot)"
    ;;
  off)
    edit off
    status
    echo "Restart the desktop to apply: sudo systemctl restart gdm3   (or reboot)"
    ;;
  status) status ;;
  *) echo "usage: $0 save-edid|on|off|status"; exit 2 ;;
esac
