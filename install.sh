#!/usr/bin/env bash
# Build spark-monitor, install it to ~/.local/bin, and run it as a systemd user
# service that starts with your desktop session.
set -euo pipefail
cd "$(dirname "$0")"

cargo build --release
install -Dm755 target/release/spark-monitor "$HOME/.local/bin/spark-monitor"
install -Dm644 spark-monitor.service "$HOME/.config/systemd/user/spark-monitor.service"
install -Dm644 spark-monitor-boot.service "$HOME/.config/systemd/user/spark-monitor-boot.service"
install -Dm644 spark-monitor-doctor.service "$HOME/.config/systemd/user/spark-monitor-doctor.service"
systemctl --user daemon-reload
systemctl --user enable spark-monitor.service
# The "back online" phone alert runs at boot, before anyone logs in, so it needs lingering.
systemctl --user enable spark-monitor-boot.service
if [ "$(loginctl show-user "$USER" -p Linger --value 2>/dev/null)" != yes ]; then
  echo "Note: for the back-online alert after a reboot, run once: loginctl enable-linger $USER"
fi
systemctl --user restart spark-monitor.service
# Desktop Doctor's helper, if ./doctor.sh on was run: pick up the new binary.
systemctl --user try-restart spark-monitor-doctor.service 2>/dev/null || true
[ -e /etc/spark-monitor-doctor ] || echo "Tip: ./doctor.sh on lets spark-monitor restart a crashed or stuck desktop by itself."

for tool in ffmpeg xrandr; do
  command -v "$tool" >/dev/null || echo "Note: $tool is not installed; video mode / sound / resolution switching need it."
done

sleep 1
systemctl --user --no-pager status spark-monitor.service | head -5
echo
echo "Open (after the SSH tunnel): $("$HOME/.local/bin/spark-monitor" --print-url)"
echo "Logs:                        journalctl --user -u spark-monitor -f"
