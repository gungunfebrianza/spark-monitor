# spark-monitor

A tiny remote desktop and system monitor for a headless Linux (X11) machine,
used from a browser on macOS or Windows. There is nothing to install on the
client side.

- **Server:** one Rust binary (~2 MB). One shared capture serves every viewer.
  It copies only the areas XDamage reports out of the X server (MIT-SHM),
  diffs 64×64 tiles, and JPEG-encodes the changes. Scrolling is detected and
  sent as "move these pixels" instead of new images. Areas that stop changing
  are re-sent once at high quality (4:4:4), so text ends up crisp. Mouse and
  keyboard are injected with XTEST.
- **Client:** a single web page embedded in the binary, installable as an app.
- **Cost:** nothing while nobody is connected (the capture thread sleeps and
  frees its buffers). While you watch, the cost follows what changes on
  screen: a blinking cursor is a few KB/s. Each viewer has at most two frames
  in flight, so a slow link gets fewer frames instead of growing lag.

## Features

| | |
|---|---|
| **Image modes** | **Auto** adapts JPEG quality to your network (from the time each frame takes to be drawn). **Fast / Balanced / Sharp** fix it. **Video** streams H.264 from the GPU's NVENC encoder (x264 fallback), decoded by the browser (WebCodecs): best for video and fast motion. |
| **Sound** | Desktop audio as Opus (or raw PCM in browsers without an Opus decoder). Click the speaker. |
| **Clipboard** | Two-way. Copy on the Spark, paste on your Mac/PC, and the other way round with Ctrl+V / ⌘V. |
| **Files** | Drop files on the window to upload them to `~/Downloads`. The Files panel lists that folder for download. |
| **Monitor** | CPU, GPU, memory, temperatures, power, network and disk activity with 5-minute graphs, disk usage, top processes. Values turn amber/red when high; GPU ≥ 85 °C raises an alert. |
| **Resolution** | More menu › Resolution: pick a mode, or **Match window** for pixel-sharp text. This changes the real screen too; the original is restored when everyone has disconnected (after 10 s) and when the server stops. |
| **Several viewers** | The newest connection gets mouse and keyboard; others watch and can **Take control**. |
| **Keys menu** | Super, Alt+Tab, Alt+F4, Ctrl+Alt+T, Super+L, PrtSc, F11, Esc, Ctrl+Alt+Del, for shortcuts your own computer would catch. |
| **Screenshot** | More › Save screenshot: a lossless PNG straight from the server. |
| **Status** | Connection banner with retry, fps, bandwidth and round-trip latency in the toolbar, a hint when the keyboard is not captured. |
| **Fullscreen** | The toolbar hides and comes back at the top edge. In Chrome/Edge, shortcuts like Ctrl+W and Alt+Tab go to the Spark. |

## Install on the Spark

```sh
./install.sh        # builds, installs to ~/.local/bin, enables a systemd user service
```

It prints the URL with the access token. The token lives in
`~/.config/spark-monitor/token`; `spark-monitor --print-url` shows the URL again.
Video mode and sound need `ffmpeg`, resolution switching needs `xrandr`.

## Connect from your Mac or Windows PC

By default the server only listens on localhost. You reach it through SSH,
which encrypts the stream and requires your login.

**Mac** (Terminal) or **Windows** (PowerShell; OpenSSH is built in):

```sh
ssh -N -L 7070:localhost:7070 <user>@<hostname>.local
```

Leave that running, then open the printed URL (http://localhost:7070/#token=…)
in Chrome, Edge or Safari. The browser remembers the token.

**One-click:** once connected, More › *Download Mac launcher* / *Download
Windows launcher* gives you a script that opens the tunnel and the page.
On the Mac run `chmod +x ~/Downloads/spark-monitor.command` once, then
double-click it (the first time: right-click › Open).

**As an app:** More › *Install as app* (Chrome/Edge), or File › Add to Dock in Safari.

If `<hostname>.local` doesn't resolve on Windows, use the machine's LAN IP
address or its Tailscale IP.

### Without the SSH tunnel

- **Tailscale (encrypted, works anywhere):**
  `spark-monitor --listen <tailscale-ip>:7070`, then open
  `http://<tailscale-ip>:7070` from any device on your tailnet.
  Note that video mode, sound and the clipboard need a "secure" page, which
  browsers only grant to `localhost` and `https`; over a plain address they
  fall back (JPEG, no sound, clipboard via a Copy button).
- **Plain LAN:** `--listen 0.0.0.0:7070`, plus a firewall rule
  (e.g. `sudo ufw allow from 192.168.1.0/24 to any port 7070 proto tcp`, using your subnet).
  Traffic, including the token, is then unencrypted on your LAN.

## Keyboard

Keys are sent by physical position, and the Linux keyboard layout decides
which character you get. On a Mac, **Cmd acts as Ctrl** (More menu) so Cmd+C,
Cmd+V, Cmd+T behave as you expect.

## Options

```
--listen ADDR      Address to listen on        [default: 127.0.0.1:7070]
--fps N            Max frames per second       [default: 30]
--quality N        Starting JPEG quality       [default: 70]
--hq-quality N     JPEG quality once settled   [default: 90]
--poll             Capture every frame instead of relying on XDamage
--token TOKEN      Access token (default: ~/.config/spark-monitor/token)
--print-url        Print the URL with the token and exit
```

`SPARK_MONITOR_DEBUG=1` prints per-second damage, grab, frame, bandwidth and
encode-time counters.

## Safety

- Every request needs the token (compared in constant time). Wrong tokens are
  answered slowly, about two guesses a second at most.
- The token is printed only to a terminal, never to the system journal.
- WebSocket messages from the browser are capped at 2 MB.
- On disconnect, on a change of controller and on shutdown (SIGTERM or
  Ctrl+C), every key and mouse button still held is released.
- If capture fails or crashes, viewers see the error and capture restarts by
  itself every 2 s.
- Uploads are written to a hidden temporary file and only appear once
  complete; they never overwrite an existing file. Downloads are limited to the
  Downloads folder.

## Notes

- Requires a logged-in X11 desktop session (GNOME on Xorg). It finds the display
  on its own when started from SSH or systemd.
- If no monitor is plugged in, the NVIDIA driver may not keep a usable screen.
  A cheap HDMI dummy plug makes that reliable.
- `cargo test` runs unit tests; `cargo test --release -- --ignored --nocapture`
  runs a scroll-detection benchmark.
