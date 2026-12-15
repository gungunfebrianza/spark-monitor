#!/usr/bin/env bash
# Build spark-monitor, install it to ~/.local/bin, and run it as a systemd user
# service that starts with your desktop session.
set -euo pipefail
cd "$(dirname "$0")"

cargo build --release
install -Dm755 target/release/spark-monitor "$HOME/.local/bin/spark-monitor"
install -Dm644 spark-monitor.service "$HOME/.config/systemd/user/spark-monitor.service"
systemctl --user daemon-reload
systemctl --user enable spark-monitor.service
systemctl --user restart spark-monitor.service

for tool in ffmpeg xrandr; do
  command -v "$tool" >/dev/null || echo "Note: $tool is not installed; video mode / sound / resolution switching need it."
done

sleep 1
systemctl --user --no-pager status spark-monitor.service | head -5
echo
echo "Open (after the SSH tunnel): $("$HOME/.local/bin/spark-monitor" --print-url)"
echo "Logs:                        journalctl --user -u spark-monitor -f"
