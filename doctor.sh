#!/bin/bash
# Desktop Doctor's one-time setup: let spark-monitor restart a crashed or stuck desktop.
#
# When GNOME crashes ("Oh no! Something has gone wrong") or the Spark is stuck at the login
# screen, the fix is restarting the login screen (systemctl restart gdm). That needs root, so
# this installs a polkit rule that lets your user run exactly that one command without a
# password, and starts the always-on helper (spark-monitor-doctor.service) that catches a
# stuck login screen while spark-monitor itself isn't running.
#
#   ./doctor.sh on       turn it on (asks for your password once)
#   ./doctor.sh off      remove the rule and the helper
#   ./doctor.sh status
#
# Restarting the desktop closes the apps open on it. SSH sessions, tmux and services keep running.
# Whether it also fixes things by itself (after 3 minutes) is a switch in the page's Spark tab.
set -euo pipefail
RULE=/etc/polkit-1/rules.d/50-spark-monitor-doctor.rules
MARK=/etc/spark-monitor-doctor
USER_NAME=$(id -un)
SUDO="sudo"
[ -n "${SUDO_ASKPASS:-}" ] && [ -n "${DISPLAY:-}" ] && SUDO="sudo -A"

status() {
  [ -e "$MARK" ] && echo "Restart without a password: on (user $(cat "$MARK"))" || echo "Restart without a password: off"
  echo "Helper: $(systemctl --user is-active spark-monitor-doctor.service 2>/dev/null || true)"
}

case "${1:-status}" in
  on)
    tmp=$(mktemp)
    cat > "$tmp" <<RULES
// spark-monitor's Desktop Doctor (doctor.sh): $USER_NAME may restart the login screen, and
// nothing else, without a password.
polkit.addRule(function(action, subject) {
  if (action.id == "org.freedesktop.systemd1.manage-units" &&
      subject.user == "$USER_NAME" &&
      (action.lookup("unit") == "gdm.service" || action.lookup("unit") == "gdm3.service") &&
      action.lookup("verb") == "restart") {
    return polkit.Result.YES;
  }
});
RULES
    $SUDO install -m 644 "$tmp" "$RULE"
    echo "$USER_NAME" > "$tmp"
    $SUDO install -m 644 "$tmp" "$MARK"
    rm -f "$tmp"
    install -Dm644 "$(dirname "$0")/spark-monitor-doctor.service" "$HOME/.config/systemd/user/spark-monitor-doctor.service"
    systemctl --user daemon-reload
    systemctl --user enable --now spark-monitor-doctor.service
    status
    ;;
  off)
    $SUDO rm -f "$RULE" "$MARK"
    systemctl --user disable --now spark-monitor-doctor.service 2>/dev/null || true
    status
    ;;
  status) status ;;
  *) echo "usage: $0 on|off|status"; exit 2 ;;
esac
