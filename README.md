<div align="center">

<img src="docs/icon.svg" width="96" alt="spark-monitor icon">

# spark-monitor

**A tiny remote desktop and system monitor for a headless Linux box, in your browser.**

One ~2.7 MB Rust binary on the server. Nothing to install on your Mac or PC.

![Rust](https://img.shields.io/badge/Rust-2024-dea584?logo=rust&logoColor=white)
![Linux X11](https://img.shields.io/badge/server-Linux%20%C2%B7%20X11-76b900?logo=linux&logoColor=white)
![Clients](https://img.shields.io/badge/client-Chrome%20%C2%B7%20Edge%20%C2%B7%20Safari-338ced)
![NVENC](https://img.shields.io/badge/video-NVENC%20H.264-76b900?logo=nvidia&logoColor=white)

<img src="docs/preview.gif" width="900" alt="Animated tour: the remote desktop with a training log scrolling, the monitor panel with live graphs, the files panel, the special-keys menu and the More menu">

<sub>Demo desktop and sample data, captured through spark-monitor itself.</sub>

</div>

---

Built for an NVIDIA DGX Spark with no monitor attached, but it works on any
Linux machine running an X11 desktop. Open a browser tab and you get the screen,
mouse, keyboard, sound, clipboard, file transfer and live GPU / CPU graphs,
all over a single SSH tunnel.

## Highlights

|  |  |
|---|---|
| ⚡ **Only sends what changed** | XDamage tells it which areas changed. It grabs only those over shared memory, diffs 64×64 tiles and JPEG-encodes just the changes. Scrolling is detected and sent as "move these pixels". |
| 🔍 **Sharp text** | Areas that stop changing are re-sent once at high quality with full colour (4:4:4). |
| 🎬 **GPU video mode** | H.264 from NVENC (x264 fallback), decoded in the browser with WebCodecs. Use it for video and fast motion. |
| 📶 **Adapts to the network** | Auto quality follows the measured round trip. At most two frames are in flight, so a slow link drops frames instead of building up lag. |
| 🔊 **Sound** | Desktop audio as Opus, played with a ~60 ms jitter buffer. |
| 📋 **Clipboard** | Two-way, including large copies (X11 INCR). |
| 📁 **Files** | Drop files on the window to upload them. Download from `~/Downloads`. |
| 📈 **Monitor** | CPU, GPU, memory, temperatures, power, network and disk graphs, plus top processes and overheating alerts. |
| 🖥️ **Resolution** | Switch modes or match your window. The original mode comes back when everyone leaves. |
| 👥 **Several viewers** | The newest viewer gets control. Others can watch and take control with one click. |
| 📲 **Installable** | Works as a PWA, and the server generates Mac and Windows launchers. |
| 💤 **Free when idle** | With nobody connected, it uses 0% CPU and frees its frame buffers. |

## Screenshots

<p align="center">
  <img src="docs/monitor.jpg" width="900" alt="Remote desktop with the monitor panel open: CPU, GPU, memory, temperature, power, network and disk graphs, plus a process table">
</p>

<p align="center">
  <img src="docs/panels.jpg" width="900" alt="The monitor panel, the files panel, the special-keys menu and the More menu side by side">
  <br><sub>Monitor panel · Files panel · Special-keys menu · More menu</sub>
</p>

<details>
<summary>Plain desktop view</summary>
<p align="center"><img src="docs/desktop.jpg" width="900" alt="Remote desktop view with the toolbar showing CPU, RAM, GPU, temperature, power, fps, bandwidth and latency"></p>
</details>

## How it works

```mermaid
flowchart LR
    subgraph Spark["Linux box (X11)"]
        X[X server] -- XDamage + MIT-SHM --> C[capture thread]
        C -- changed tiles --> J[JPEG encoder]
        C -- scroll --> S[copy rects]
        C -- video mode --> V[ffmpeg NVENC]
        P[PipeWire] --> A[ffmpeg Opus]
        K[clipboard thread] <--> X
        I[XTEST input] --> X
        J & S & V & A --> W[axum WebSocket :7070]
    end
    W == SSH tunnel ==> B["Browser<br/>canvas · WebCodecs · Web Audio"]
    B -- mouse / keys / acks --> W
    W --> I
```

The browser acknowledges each frame after drawing it. That gives the server
its round-trip measurement, which drives auto quality and flow control.

### Measured on a DGX Spark (1920×1080)

| Scenario | Result |
|---|---|
| Scrolling terminal output, live screen | **14 KB** sent, vs 1.9 MB with plain tile diffing |
| Scroll benchmark, 30 frames | **19× less data** and **39% less CPU** than JPEG-only |
| Blinking cursor | a few KB/s |
| Nobody connected | 0% CPU, ~23 MB RAM |
| Video mode | 6–10 ms to encode each frame on NVENC |
| Sound | about 90 ms from the Spark to your speakers |

## Install on the Linux box

```sh
git clone https://github.com/gungunfebrianza/spark-monitor.git
cd spark-monitor
./install.sh        # builds, installs to ~/.local/bin, enables a systemd user service
```

`install.sh` prints the URL with your access token. The token is stored in
`~/.config/spark-monitor/token`, and `spark-monitor --print-url` shows the URL again.

- **Requirements:** Rust, plus a logged-in X11 desktop session (for example GNOME on Xorg).
- **Optional:** `ffmpeg` for video mode and sound, and `xrandr` for changing the resolution.

## Connect from your Mac or Windows PC

The server only listens on localhost. You reach it through SSH, which encrypts
the stream and requires your login.

```sh
ssh -N -L 7070:localhost:7070 <user>@<hostname>.local    # Mac Terminal or Windows PowerShell
```

Leave that running, then open the printed `http://localhost:7070/#token=…`
in Chrome, Edge or Safari. The browser remembers the token.

> **One-click:** More › *Download Mac launcher* / *Windows launcher* gives you
> a script that opens the tunnel and the page. On a Mac, run
> `chmod +x ~/Downloads/spark-monitor.command` once, then double-click it.
> The first time, use right-click › Open.
>
> **As an app:** More › *Install as app* (Chrome/Edge), or File › Add to Dock (Safari).

If `<hostname>.local` doesn't resolve on Windows, use the machine's LAN IP
address or its Tailscale IP.

<details>
<summary>Without the SSH tunnel</summary>

- **Tailscale (encrypted, works anywhere):** run
  `spark-monitor --listen <tailscale-ip>:7070`, then open
  `http://<tailscale-ip>:7070` from any device on your tailnet. Browsers only
  allow video mode, sound and the clipboard on `localhost` and `https` pages.
  Over a plain address the page falls back to JPEG, no sound, and a Copy
  button for the clipboard.
- **Plain LAN:** run `--listen 0.0.0.0:7070` and add a firewall rule for your
  subnet, for example `sudo ufw allow from 192.168.1.0/24 to any port 7070 proto tcp`.
  Traffic, including the token, then crosses your LAN unencrypted.

</details>

## Using it

| Control | What it does |
|---|---|
| **Auto / Fast / Balanced / Sharp / Video** | Picks the image mode. Auto adapts to your network; Video uses H.264. |
| 🔈 | Turns desktop sound on or off. |
| **Keys ▾** | Sends shortcuts your own computer would catch: Super, Alt+Tab, Alt+F4, Ctrl+Alt+T, Super+L, PrtSc, F11, Esc, Ctrl+Alt+Del. |
| 📈 / 📁 | Opens the Monitor or Files panel. |
| **⋯** | Resolution, lossless PNG screenshot, redraw, install as app, launchers. |
| **Fit / 1:1** | Scales the screen to the window, or shows actual pixels. |
| ⛶ **Fullscreen** | Hides the toolbar until you touch the top edge. Chrome and Edge also send shortcuts like Ctrl+W to the Linux box. |

Keys are sent by physical position, and the Linux keyboard layout decides which
character you get. On a Mac, **Cmd acts as Ctrl** (a More-menu option), so
⌘C, ⌘V and ⌘T do what you expect.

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

Set `SPARK_MONITOR_DEBUG=1` for per-second damage, grab, frame, bandwidth and
encode-time counters. Logs: `journalctl --user -u spark-monitor -f`.

## Safety

- **Access:** every request needs the token, compared in constant time. Wrong
  tokens are answered slowly, so there are at most about two guesses a second.
- **Logs:** the token is printed only to a terminal, never to the system journal.
- **Limits:** WebSocket messages from the browser are capped at 2 MB.
- **No stuck keys:** held keys and mouse buttons are released on disconnect,
  on a change of controller, and on shutdown.
- **Recovery:** if capture fails or crashes, viewers see the error and capture
  restarts by itself.
- **Files:** uploads appear only once complete and never overwrite an existing
  file. Downloads are limited to the Downloads folder.

## Notes

- **No monitor attached:** the NVIDIA driver may not keep a usable screen.
  A cheap HDMI dummy plug makes that reliable.
- **Tests:** `cargo test` runs the unit tests, and
  `cargo test --release -- --ignored --nocapture` runs the scroll benchmark.
