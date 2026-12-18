# spark-monitor

A tiny remote desktop for an X11 Linux box (a DGX Spark): Rust server, one embedded web page.
This repository is public: no real hostnames, tailnet names, usernames, IPs or screen content
in code, docs, tests or screenshots.

## Layout

- `src/main.rs`: arguments, the `App` state, viewers and control (`Clients`), the WebSocket session.
- `src/web.rs`: every HTTP endpoint besides the WebSocket.
- `src/auth.rs`: master token, device keys (`devices.json`), single-use tickets, `--rotate-token`.
- `src/capture.rs`, `video.rs`, `audio.rs`, `clipboard.rs`, `input.rs`: the live picture, sound, clipboard (and its in-memory history), input.
- `src/codec.rs`: libjpeg-turbo JPEG (vendored, built by the `turbojpeg` crate with cmake) and lossless indexed PNG for few-colour tiles.
- `src/doctor.rs`: Desktop Doctor (crash screen, stuck login screen; `--doctor` helper; `doctor.sh` installs the polkit rule).
- `src/monitor.rs`: the monitor's input over DDC/CI (`ddcutil`).
- `src/windows.rs`: windows under a point, their frames, the active one (follow a window, handoff).
- `src/shell.rs`: the rescue shell (a pty behind `/api/shell`); the page's terminal is xterm.js in `web/vendor/`.
- `src/display.rs`: phone mode and resolution, with crash-safe `restore.json`.
- `src/guard.rs`: settings (`settings.json`), screen lock (loginctl), idle inhibitor, memory guard (app.slice), "Stop it".
- `src/alerts.rs`: phone alerts through Spark Deck's ntfy, with ticketed buttons.
- `src/screenwatch.rs`: "Tell me when…" area watches and the replay recorder. `src/grab.rs`: one-off screen grabs.
- `src/phone.rs`: the phone screen (Xvfb + dbus + openbox + a `--child` spark-monitor, relayed under `/phone/`).
- `src/seedreel.rs`: Seedreel's engine on this machine: the `/seedreel/` proxy (and the tab's cookie), its jobs' processes labelled, named in alerts, 🔔 when it sends no notices itself.
- `src/tailnet.rs`: owner-only check, device names and relay detection from `tailscale`.
- `web/index.html`: the whole client. `__BUILD__` is replaced with a hash of the page, so open pages reload after an update.
  Drawing goes through `makePainter`, run in a Web Worker (OffscreenCanvas) when possible; `?draw=page` forces the page.
  The page's tile cache (an atlas, `?cache=` on `/ws`) is filled and read only as the server says; `?cache=0` turns it off.
  `frames` is per second; `drawn` counts every frame drawn.

## Checks

```sh
cargo build --release && cargo clippy --release   # 3 old clippy notes in capture.rs/web.rs are known
make test        # unit tests
make test-e2e    # real server on a virtual screen + headless Chrome, ~2 min
```

Test pages that must keep receiving pictures need `tab({ window: true })`: a background tab is
hidden, and a hidden page pauses its picture.

`make test-e2e` must stay safe to run on the live machine: the server under test gets its own
HOME and X display, and `tests/e2e/fakebin/` stands in for xrandr, gsettings, loginctl, systemctl, ddcutil, xdg-open
and gnome-session-inhibit. Never test phone mode, locking, the memory cap or input on the real
desktop (DISPLAY=:0 since the pinned HDMI screen; it was :1); add a stand-in instead.

## Running

- Installed as the systemd user service `spark-monitor` on 127.0.0.1:7070 (`./install.sh`), published
  on the tailnet by `./tailscale.sh`. Check `curl -s localhost:7070/` before restarting: someone may be
  viewing (`journalctl --user -u spark-monitor` shows connections).
- Commands that may need the user's password use `sudo -A` (a pop-up asks them).
- Never print the token or a device key into logs, the journal or a commit.

## Working with Spark Deck

Spark Deck (the phone app, `~/spark-deck`, a private repository) embeds this page in its Desktop tab
and talks to it through `window.ReactNativeWebView` / `window.smBridge` (see "bridge" in
`web/index.html`: back, visible, haptic, copy, paste, open, fullscreen, ask). Its server asks this
one for tickets, thumbnails and the viewer list with the master token.

Other Claude sessions often work in `~/spark-deck` at the same time. Before editing there, message
the session working on it (ListAgents, then SendMessage) and wait for a reply; keep changes to the
bridge compatible both ways (an older app with a newer page and the other way round), and never
start an EAS build without the user's approval.
