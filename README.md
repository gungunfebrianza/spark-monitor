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
over an SSH tunnel at home, or over Tailscale from anywhere, including your phone.

## Highlights

|  |  |
|---|---|
| ⚡ **Only sends what changed** | XDamage tells it which areas changed. It grabs only those over shared memory, diffs 64×64 tiles and encodes just the changes with libjpeg-turbo. Scrolling is detected and sent as "move these pixels". In a big update, the area around your pointer goes first. |
| 🧠 **Tile memory** | The browser keeps finished tiles. A window or workspace you switch back to is drawn from there: "tile 812 goes here" instead of a new picture. |
| 🔭 **Sends what you see** | Zoomed in on a phone, only the visible part (plus a margin) is sent; the rest follows when you pan or zoom out. |
| ⌨️ **Typing fast lane** | Right after a key press, the change is grabbed and sent at once, without waiting for the next frame slot or for an acknowledgement. |
| 🔍 **Sharp text** | Tiles with few colours (text on a plain background, menus, icons) go out as lossless PNG: sharp at once and usually several times smaller. Other areas that stop changing are re-sent once at high quality with full colour (4:4:4). |
| 🎬 **GPU video mode** | H.264 from NVENC (x264 fallback), decoded in the browser with WebCodecs. Use it for video and fast motion. |
| 📶 **Adapts to the network** | Auto quality follows the measured round trip. At most two frames are in flight, so a slow link drops frames instead of building up lag. |
| 🔊 **Sound** | Listen to the Spark’s default output in the background or pause the picture for audio-only streaming. |
| 📋 **Clipboard** | Two-way, including large copies (X11 INCR), plus a history of recent copies from either side (kept in memory only). |
| 📁 **Files** | Drop files on the window to upload them. Download from `~/Downloads`. |
| 📈 **Monitor** | CPU, GPU, memory, temperatures, power, network and disk graphs, plus top processes and overheating warnings. |
| 🖥️ **Resolution** | Switch modes or match your window. The original mode comes back when everyone leaves. |
| 👥 **Several viewers** | The newest viewer gets control, unless someone is busy at it: then the newcomer watches. Hand control to another viewer, or disconnect one. |
| 🔐 **A key per device** | Each browser or phone signs in with a key of its own (unused for 30 days: signed out). Spark Deck and phone alerts carry one-time tickets, never the token. `--rotate-token` starts over. |
| 🔒 **Lock when you leave** | Nothing locks while you're viewing. A few minutes after the last viewer leaves, the Spark locks; unlock it from your phone with one tap. |
| 👀 **Tell me when…** | Mark an area of the screen: your phone is told when it stops changing (a training run, a download) or when it changes. |
| ⏪ **Replay** | A small picture every 10 s when the screen changes, kept for a few hours: see what happened while nobody was looking. |
| 🛡️ **Memory guard** | A cap on everything you start (apps, terminals, Claude), so a runaway program is stopped instead of the whole Spark freezing. |
| 📱 **Phone screen** | A second, portrait desktop just for the phone, with an app launcher and window switcher. The real monitor stays as it is. |
| 🌍 **From anywhere** | `./tailscale.sh` publishes it at `https://<machine>.<tailnet>.ts.net:7070` with a real certificate. Only your tailnet can reach it, and only your own Tailscale account gets in. |
| 📱 **Phone-ready** | A phone layout with tabs at the bottom, trackpad or tap mode, on-screen mouse buttons, a magnifier, pinch and double-tap zoom, a phone keyboard that types any character, and your own shortcut buttons. |
| 🔄 **Phone mode** | Turns the Spark's desktop upright and enlarges it, so apps fit a phone screen. Everything is put back when you're done. |
| 🪶 **Data saver** | Half resolution at up to 12 fps: about 4–6× less data on mobile data. The picture pauses while the app is in the background. |
| 🔔 **Phone alerts** | Through Spark Deck's notifications: memory almost full, a program killed for lack of memory, a process you picked has ended, a new device on the desktop, the Spark is back after a reboot. With buttons: *Stop it*, *Open desktop*, *Ignore 1 h*. |
| 📲 **Installable** | Works as a PWA, and the server generates Mac and Windows launchers. |
| 🩺 **Desktop Doctor** | Notices GNOME's "Oh no! Something has gone wrong" screen, or a Spark stuck at the login screen, and restarts the desktop: from an alert button, from the page, or by itself. |
| 🖥️ **Monitor input** | Hand the shared monitor to your PC or Mac from the page (DDC/CI), and back. |
| 📤 **Send to Spark** | Share a link or a file from your phone's share menu, or drop a link on the window: it opens in the Spark's browser, lands on its clipboard, or goes to Downloads. |
| 🔎 **Command search** | Press Shift twice (or 🔍) and type: every action, mode and shortcut by name. |
| 🆘 **Rescue shell** | A terminal on the Spark right in the page, for when the desktop itself is stuck and there's no SSH app at hand. |
| 🪟 **Pop-out** | The screen, or one area of it (a training log), in a small window that stays on top of your other apps. Click it to come back. |
| 🎯 **Follow a window** | On the phone, tap a window: the view frames it and keeps it framed while it moves or resizes. |
| 🔁 **Pick up where you left off** | Open the phone after working at the computer: it takes control and opens zoomed on the window you were using. |
| 📷 **Pair by QR code** | *⋯ › Pair a phone* shows a QR code; scanning it signs the phone in once, within 5 minutes. No token to copy. |
| 👆 **App icon shortcuts** | Long-press the installed app: *Unlock*, *Screenshot*, *Restart desktop*, *Monitor: PC*. |
| 💤 **Free when idle** | With nobody connected, it uses 0% CPU and frees its frame buffers. |

## Listen from a PC or Mac

Play a file or browser tab on the Spark. Open the speaker button in Spark Monitor
and choose **Start listening**. All applications playing through the default output
are audible, including notifications. Volume changes apply only to this browser.
Use **Audio only** to pause the picture and **Show desktop** to restore it.
The remote session stays connected. Stop listening or disconnect when finished.

Background playback is enabled by default. Browsers may suspend tabs during
sleep or require a click on **Retry** after waking. The speaker panel shows
the current stream format, capture errors and automatic retry status.

Balanced uses 128 kbps Opus. Choose 48, 64, 192 or 256 kbps, or use Auto
to adapt to sustained changes in network round-trip time. PCM uses 1,536 kbps
and is also the fallback when the browser cannot decode Opus.

On the Spark, use ffmpeg with PulseAudio and libopus support and a running
PulseAudio or PipeWire Pulse session. Install `pactl` (Ubuntu package
`pulseaudio-utils`) for headless setup. If `pactl list short sinks` succeeds
with no outputs, listening creates a virtual stereo sink for the audio session.
Existing outputs, including Dummy Output, are preserved. If the stream is silent,
check the application's output routing and mute settings on the Spark.

## Play music from Files

Use **▶** next to a track in **Files** to play it on your PC or Mac. **+** adds a
track to the queue and starts playback if the queue was empty. Clicking the
filename still downloads it. Desktop audio can stay off. Playback happens
in your browser, independently of other viewers and the Spark’s speakers.

Drag the track title to move the player. **−** collapses it, **↗** opens the
controls in a separate window, and **×** stops playback and clears the queue.
Keep the original tab open. Use **Queue** to reorder or remove tracks.
Media keys work through the browser’s Media Session support.

MP3, FLAC, WAV, AAC, M4A, Ogg and Opus files in Downloads stream directly
using a four-hour link scoped to the selected filename. After expiry, select
the track again. Embedded tags and cover art use ffprobe and ffmpeg.
If the browser cannot decode a track, the Spark tries to convert it to
MP3 before playback (up to 64 MiB of output and two minutes of conversion).

## Music library, sound and device controls

- In **Files → Music library**, search the listed Downloads tracks by filename,
  artist, album or title. Tags load while the library is open. The Files panel
  lists up to 300 recent files. Use **Play all** to play the filtered results.
- To create a playlist, queue tracks with **+**, reorder them in **Queue**,
  then choose **Save playlist**. Lists are stored in this browser and refer
  to filenames. To edit one, play it, change the queue and save under the same name.
- Select **EQ · Spectrum** on the player for a live spectrum and five bands
  from 60 Hz to 12 kHz. Flat, Bass boost and Voice are starting points.
  EQ affects file playback. For desktop audio, **Auto** adapts Opus bitrate
  to network latency and increases buffering after repeated underruns.
- Open Spark Monitor on another device. Pick its name in the player and click
  **Move**, then **Play here** on the destination within 30 seconds. The receiver
  replaces its queue and starts at the position sent. The sender pauses when
  playback is acknowledged. This works for up to 300 tracks in the same
  server session. A separate phone desktop may have its own viewer list.

### Listen to one application

Start playback in the app on the Spark. As the desktop controller, open
the speaker panel and refresh **Source**. Choose a playback stream, then
**Start listening**. A browser can combine several tabs into one stream.
If a tab creates a new stream, refresh and reselect it.

This feature requires `pactl` (Ubuntu package `pulseaudio-utils`) with
JSON support and a PulseAudio-compatible server supporting null sinks and
loopback. A temporary output isolates the selected stream. By default a
loopback also plays it on the original output. **Private** skips that loopback.
This affects only the selected stream while listening. Stopping, switching
sources, losing the session, or pausing background audio can restore local
sound. Other streams and newly opened tabs can still be audible on the Spark.
File playback in the music player already stays on the receiving browser.

## Screenshots

<p align="center">
  <img src="docs/monitor.jpg" width="900" alt="Remote desktop with the monitor panel open: CPU, GPU, memory, temperature, power, network and disk graphs, plus a process table">
</p>

<p align="center">
  <img src="docs/panels.jpg" width="900" alt="The monitor panel, the files panel, the special-keys menu and the More menu side by side">
  <br><sub>Monitor panel · Files panel · Special-keys menu · More menu</sub>
</p>

<p align="center">
  <img src="docs/spark.jpg" width="900" alt="The Spark tab: screen lock, who is viewing, signed-in devices, area watches, replay and memory guard">
  <br><sub>The Spark tab: lock, viewers, devices, watches, replay, memory guard</sub>
</p>

<p align="center">
  <img src="docs/phone-tools.jpg" width="900" alt="On a phone: the Spark tab, the Tell me when dialog, and the phone screen's app launcher">
  <br><sub>On a phone: the Spark tab · “Tell me when…” · the phone screen's apps</sub>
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
        C -- changed tiles --> J[JPEG libjpeg-turbo / PNG]
        C -- scroll --> S[copy rects]
        C -- video mode --> V[ffmpeg NVENC]
        P[PipeWire] --> A[ffmpeg Opus]
        K[clipboard thread] <--> X
        I[XTEST input] --> X
        J & S & V & A --> W[axum WebSocket :7070]
    end
    W == SSH tunnel ==> B["Browser<br/>canvas in a worker · WebCodecs · Web Audio"]
    B -- mouse / keys / acks --> W
    W --> I
```

The browser draws in a Web Worker (OffscreenCanvas), so a busy page never
holds up the picture, and acknowledges each frame after drawing it. That gives the server
its round-trip measurement, which drives auto quality and flow control.

### Measured on a DGX Spark (1920×1080)

| Scenario | Result |
|---|---|
| Scrolling terminal output, live screen | **14 KB** sent, vs 1.9 MB with plain tile diffing |
| Scroll benchmark, 30 frames | **300 KB** with scroll detection and lossless text tiles (1.2 MB before them) |
| Encoding every tile of a full screen | **5.6 ms** with libjpeg-turbo, vs 10.3 ms with the earlier pure-Rust encoder |
| Text tiles of a code editor | **43 KB** lossless, vs 241 KB for a JPEG plus its sharp re-send |
| A 700×320 window closed and opened again | about **60 KB** the first time; then **under 1 KB** each way, from tile memory |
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

## From anywhere, with Tailscale

To use it outside your home, from a laptop or a phone, put the Spark and your
devices on [Tailscale](https://tailscale.com) and run once on the Spark:

```sh
./tailscale.sh          # publish on your tailnet (./tailscale.sh --off to stop)
```

It prints `https://<machine>.<tailnet>.ts.net:7070/#token=…`. Open that on any
device where Tailscale is on: the page trades the token for a key of that
device's own, and keeps only the key. *More › Copy link* copies a one-time
sign-in link (good for 10 minutes) for your next device.

- **Real certificate:** the page is https, so video mode, sound and the
  clipboard work just as they do through the SSH tunnel.
- **Tailnet only:** it is not on the public internet. Your router needs no
  open ports.
- **Owner only:** spark-monitor accepts requests through Tailscale only from
  devices signed in to the Spark owner's account. Other people on a shared
  tailnet and tagged devices are refused, even with the token.
- **Setup:** it needs MagicDNS and HTTPS certificates turned on in the Tailscale
  admin console. The script tells you if they're off. The setting survives
  reboots.

### On your phone

Open the link in Chrome (Android) or Safari (iPhone), then *Add to Home screen*.
Installed, it opens full screen without browser bars and keeps the phone's
screen on.

On a phone the toolbar moves to the bottom as tabs: **Desktop · Monitor ·
Files · Keyboard · Keys · More**. Monitor and Files fill the screen, and
the picture pauses while you're on them, so the dashboard uses almost no data.
Swipe a sheet down to close it.

Installed, the app is also in the phone's **share menu**: share a web page to
*spark-monitor* to open it on the Spark (or put it on its clipboard), and
share files to put them in `~/Downloads`.

| Gesture | Trackpad mode (default) | Tap mode |
|---|---|---|
| One finger | Drag to move the pointer | Drag to drag |
| Tap | Click where the pointer is | Click where you tap |
| Hold | Then drag: drag (select text, move windows) | A magnifier appears: aim, then let go to click |
| Two-finger tap | Right-click | Right-click |
| Two-finger double tap | Zoom in, or back out | Zoom in, or back out |
| Two fingers | Scroll | Scroll |
| Pinch | Zoom in and out; the view follows the pointer | Zoom |
| Three-finger tap | Middle-click (paste in Linux) | Middle-click |

In trackpad mode, round **L** and **R** buttons and a scroll strip sit at the
bottom right. Hold **L** while you slide a finger to drag. Hide them in
*More*. Double-tapping with one finger stays a double-click.

**Keyboard.** Text is typed character by character, so accents and symbols
work whatever the Spark's keyboard layout. A key bar above the keyboard adds
Esc, Tab, sticky Ctrl/Alt/❖/Shift, arrows, Home/End, PgUp/PgDn, Del and Paste.
For example, tap **Ctrl**, then **c**.

**Shortcuts** (the Keys tab). One tap for Copy, Paste, Undo, New tab, Close tab and the like,
plus commands that type themselves, such as `nvidia-smi` and `git status`.
*Edit shortcuts…* adds your own key combos (`Ctrl+Shift+T`) or text (end it
with `\n` to press Enter). They're kept in that browser.

**Clipboard.** *More › Paste from this device* types your phone's clipboard
on the Spark. *Copy from Spark* puts the Spark's clipboard on your phone.

**Phone mode** (*More › Phone mode*) changes the Spark's real desktop so apps
are laid out for a phone:

| Preset | What changes on the Spark |
|---|---|
| Portrait | Screen turned upright (1080×1920) and everything shown at 2× |
| Landscape | Everything at 2× |
| Tablet | Text 1.35× larger |
| Follow my phone | Portrait or landscape, following how you hold the phone |

With *Turn on when this phone connects* ticked, it switches on whenever that
phone takes control. It is put back when you turn it off, the moment another
device takes control (your Mac never sees it), and 10 s after the phone leaves.
A quick page reload doesn't count as leaving. If spark-monitor is killed while
phone mode is on, it puts things back the next time it starts. Anyone at the
Spark's own monitor sees the change too.

**Data saver** (*More*) sends half the resolution at up to 12 frames a second,
about 4–6× less data. *Auto* turns it on when the phone says it's on mobile data
or in data-saver mode, and when the device reaches the Spark only through a
Tailscale relay (slow). *More* also shows the data used this session.

**Video by default.** On a phone with a quick connection (under 80 ms), the
page switches to video mode once by itself: smoother and lighter. Pick a mode
in *More › Picture* and it stays.

**Sideways.** Hold the phone in landscape and the desktop fills the screen; ⋯
in the corner brings the bar back. Zoom and position are remembered.

**Phone screen** (*More › Phone screen*). A second desktop, 1080×1920 and upright,
made for the phone: apps open full screen at twice the size, and the Spark's
real monitor is never rotated (unlike phone mode). *Apps* starts any installed
app and switches between or closes its windows. It runs only while used
(a virtual screen with its own window manager), and stops after two idle hours
or from the Spark tab. Browsers get a profile of their own there.

**Inside Spark Deck.** The Desktop tab of [Spark Deck](#phone-alerts) shows this page with
the app's help: copy and paste use the phone's clipboard, downloads open in
the phone's browser, taps give a little vibration, and *More › Ask Claude about
this screen* sends a screenshot to a project's chat. The page's Monitor tab
becomes **Spark** there (the app has its own monitor).

<details>
<summary>Other ways in without the SSH tunnel</summary>

- **Tailscale without https:** run `spark-monitor --listen <tailscale-ip>:7070`,
  then open `http://<tailscale-ip>:7070`. Prefer `./tailscale.sh`: browsers
  only allow video mode, sound and the clipboard on `localhost` and `https`
  pages. Over a plain address the page falls back to JPEG, no sound, and a
  Copy button for the clipboard. This route also skips the owner-only check.
- **Plain LAN:** run `--listen 0.0.0.0:7070` and add a firewall rule for your
  subnet, for example `sudo ufw allow from 192.168.1.0/24 to any port 7070 proto tcp`.
  Traffic, including the token, then crosses your LAN unencrypted.

</details>

### Phone alerts

spark-monitor sends alerts through the same ntfy server and topic as
Spark Deck (a phone app for the Spark), read from `~/.spark-deck/config.json`, so they arrive in its
notifications. Turn them on and off at the bottom of the Monitor panel:

| Alert | When |
|---|---|
| Memory almost full | Over 93% for 15 seconds. It names the biggest process. |
| Killed: out of memory | The kernel stopped a program because memory ran out. |
| Process ended | A process you marked with 🔔 in the process list has exited. It says whether it was killed for memory. |
| Back online | The Spark has rebooted (`spark-monitor-boot.service`). It reminds you to log in at the Spark when automatic login is off. |
| GPU hot | Over 85 °C for 30 seconds. Only when Spark Deck's own GPU alerts are off, so you don't get two. |

| New device | A device opens the desktop for the first time (the very first one excepted). |
| Tell me when… | An area you marked stopped changing, or changed. |

Tapping an alert opens the desktop, already signed in (a one-time ticket).
Alerts have buttons: **Stop it** on *memory almost full* ends the biggest
program (never part of the desktop, and only if it is still the same process),
**Ignore 1 h** quiets that kind of alert, **Open desktop** opens it. A button
works once and only from your own tailnet devices. Settings live in
`~/.config/spark-monitor/alerts.json`. *Send test* checks the path end to end,
with a *Try a button* button.
The back-online alert runs before anyone logs in, so it needs
`loginctl enable-linger $USER`.

## The Spark tab

Open it from the panel (next to Monitor and Files), or the Spark tab on a phone.

- **Screen lock.** While anyone is viewing, GNOME never locks or blanks (a lock
  mid-session froze the picture). A few minutes after the last viewer has left
  (*Lock when everyone has left*), the Spark locks, so the shared monitor isn't
  left open. Locked, every viewer sees **Unlock**: one tap, no password to type.
- **Viewing now.** Who is connected and who has control. *Give control* hands
  it over; *Disconnect* drops a device. A device that has used the mouse or
  keyboard in the last 30 s keeps control when another one joins.
- **Signed-in devices.** Each with its last use; *Forget* signs one out.
- **Tell me when…** Drag over an area of the screen, then choose *stops
  changing for N minutes* or *changes*. Checked every 5 s; the alert goes to
  your phone and the watch ends. (No text recognition: it compares pictures.)
- **Replay.** A 960-pixel-wide picture every 10 s when the screen changed, kept
  for 1–24 hours in `~/.cache/spark-monitor/replay` (about 100 MB for 6 busy
  hours). Never of the lock screen. *Open* to scrub through it.
- **Memory guard.** A memory cap on systemd's `app.slice`, where every app,
  terminal, Claude and Spark Deck runs; GNOME Shell and Xorg are outside it.
  When the slice is full the kernel stops the biggest program at once, instead
  of the whole Spark swapping until the desktop dies. Default: total memory
  minus 17 GB. It is a systemd setting, so it also holds without spark-monitor.
- **Phone screen.** Running or not; open or stop it.

### After a reboot

The Spark normally waits at the login screen after a reboot, and there is no
desktop to show until someone types the password at the Spark.
`./autologin.sh on` turns on automatic login and locks the screen straight
after, so the monitor shows a lock screen and you unlock from your phone.
It asks for your password once (it edits `/etc/gdm3/custom.conf`; a copy is
kept). One catch: GNOME's keyring is unlocked by the login password, so an app
that keeps passwords there may ask for it once after a reboot.
`./autologin.sh off` puts the login screen back.

### Without a monitor

Unplug the HDMI cable, or switch the monitor to another input, and the desktop
is left with no screen: GNOME can crash ("Oh no! Something has gone wrong")
and there is nothing to show. To keep the screen when the monitor goes away,
plug the monitor in and run:

```sh
./headless-display.sh save-edid   # remember the monitor while it's connected
./headless-display.sh on          # asks for your password: edits /etc/X11/xorg.conf (a copy is kept)
```

Then reboot, or run `sudo systemctl restart gdm3`. The NVIDIA driver then
always treats the HDMI output as connected to that monitor, cable or not, and
the desktop stays at its resolution. HDMI sound stays available, so
spark-monitor's audio keeps working. `./headless-display.sh off` undoes it.

### Monitor input

With the cable left in, hand the monitor to another computer from the page:
*Spark tab › Monitor* (or *More › Monitor input*). It lists the monitor's
inputs over DDC/CI (`ddcutil`); name each one once (Spark, PC, Mac) and tap
*Show*. DDC/CI has to be on in the monitor's menu. Together with
`./headless-display.sh on`, the Spark's desktop stays up while the monitor
shows your PC.

### Desktop Doctor

Run once, on the Spark: `./doctor.sh on` (it asks for your password). It
lets your user restart the login screen, and nothing else, without a
password, and starts a small always-on helper.

- **GNOME crashed** ("Oh no! Something has gone wrong"): the page shows a
  *Restart desktop* button and your phone gets an alert with one. Nobody
  pressed it after 3 minutes? It restarts by itself (a switch in the Spark tab).
- **Stuck at the login screen** although automatic login is on: the helper
  restarts the login screen after a minute, which logs in again. At most twice
  an hour; then it tells your phone and leaves it alone.

Restarting closes the apps open on the desktop. SSH, tmux and services keep
running. `./doctor.sh off` removes it.

### Rescue shell

*⋯ › Rescue shell* (or *Open a shell* on the crash banner) opens your login
shell on the Spark in the page, with Esc, Tab, Ctrl and arrow keys on a phone.
It works while spark-monitor runs, also when GNOME has crashed or the picture
is frozen. At the login screen (no desktop session) spark-monitor itself isn't
running; Desktop Doctor handles that case. Closing the terminal hangs it up.
Turn it off in the Spark tab.

### Seedreel

Seedreel is a video renderer; `npx seedreel serve` runs its engine on
`127.0.0.1:7870`, on the Spark itself. The panel's **Seedreel** tab shows the
engine's own page (its jobs, approvals and recent frames), through
spark-monitor at `/seedreel/`, behind the same sign-in. When the engine isn't
running, the tab says how to start it.

- **Process list:** a running job's processes (node, Chromium, ffmpeg) read
  *🎬 Seedreel: render &lt;film&gt;* instead of only their names.
- **Alerts:** *Killed: out of memory*, *Memory almost full*, *Stopped* and
  *Process ended* name the job, e.g. *chrome in Seedreel render &lt;film&gt;, job
  e1abc*.
- **🔔 by itself:** while Seedreel sends no phone notices of its own, its
  running jobs are watched, so *Process ended* tells you when one is done (and
  how it ended). When it does send them (the same topic), spark-monitor stays
  quiet. Take a job's 🔔 off and it stays off.
- **Port:** `seedreelPort` in `~/.config/spark-monitor/settings.json`, else
  `SEEDREEL_ENGINE_PORT`, else 7870. Jobs are asked for at most every 10 s,
  only while a page is open or alerts are on.

## Using it

| Control | What it does |
|---|---|
| **Auto / Fast / Balanced / Sharp / Video** | Picks the image mode. Auto adapts to your network; Video uses H.264. |
| 🔈 | Open desktop audio controls for listening, local volume and stream quality. |
| **Keys ▾** | Your shortcuts (editable), plus keys your own computer would catch: Super, Alt+Tab, Alt+F4, Ctrl+Alt+T, Super+L, PrtSc, F11, Esc, Ctrl+Alt+Del. |
| 📈 / 📁 | Opens the Monitor or Files panel. |
| **⋯** | Phone mode, phone screen, *Tell me when…*, replay, monitor input, follow a window, pop-out, rescue shell, data saver, resolution, clipboard buttons, lossless PNG screenshot, redraw, pair a phone, install as app, launchers. |
| ⧉ **Pop-out** | The screen in a small always-on-top window (Chrome and Edge). *⋯ › Pop out an area…* shows just a part of it. |
| **Fit / 1:1** | Scales the screen to the window, or shows actual pixels. |
| 🔍 or **Shift Shift** | Search every command by name: *sound*, *lock*, *phone mode*, *monitor PC*, your shortcuts… |
| **Drop a link** | Offers to open it in the Spark's browser, put it on the Spark's clipboard, or type it. |
| ⛶ **Fullscreen** | Hides the toolbar until you touch the top edge. Chrome and Edge also send shortcuts like Ctrl+W to the Linux box. |

Keys are sent by physical position, and the Linux keyboard layout decides which
character you get. On a Mac, **Cmd acts as Ctrl** (a More-menu option), so
⌘C, ⌘V and ⌘T do what you expect.

## Third-party code

The rescue shell's terminal is [xterm.js](https://xtermjs.org) 6.0 (MIT,
`web/vendor/`, license in `web/vendor/LICENSE.xterm`), built into the binary and
loaded only when a shell is opened.

## Options

```
--listen ADDR      Address to listen on        [default: 127.0.0.1:7070]
--fps N            Max frames per second       [default: 30]
--quality N        Starting JPEG quality       [default: 70]
--hq-quality N     JPEG quality once settled   [default: 90]
--poll             Capture every frame instead of relying on XDamage
--token TOKEN      Access token (default: ~/.config/spark-monitor/token)
--print-url        Print the URL with the token (and the Tailscale one, if
                   published) and exit
--notify-boot      Send the back-online phone alert, then exit (run at boot);
                   with --force, even when the Spark has been up a while
--rotate-token     Make a new access token: every browser and phone signs
                   in again (Spark Deck picks it up by itself)
--doctor           Desktop Doctor's always-on helper (doctor.sh starts it)
```

Set `SPARK_MONITOR_DEBUG=1` for per-second damage, grab, frame, bandwidth and
encode-time counters. Logs: `journalctl --user -u spark-monitor -f`.

## Safety

- **Access:** every request needs the token or a device key, compared in
  constant time. Wrong ones are answered slowly, so there are at most about
  two guesses a second. Pages keep only their device key; tickets (sign-in,
  download, alert buttons) work once and expire. Keys are in
  `~/.config/spark-monitor/devices.json` (mode 600).
- **Dead connections:** the server pings every 10 s and drops a viewer that
  hasn't answered for 30 s, so a phone that lost its network doesn't hold
  control.
- **Updates:** an open page reloads itself when spark-monitor was updated.
- **Tailscale:** requests through `tailscale serve` must also carry the Spark
  owner's Tailscale identity. Tailscale sets that header itself, and a client
  can't forge it. Requests through any other proxy are refused.
- **Logs:** the token is printed only to a terminal, never to the system journal.
- **Limits:** WebSocket messages from the browser are capped at 2 MB.
- **No stuck keys:** held keys and mouse buttons are released on disconnect,
  on a change of controller, and on shutdown.
- **Recovery:** if capture fails or crashes, viewers see the error and capture
  restarts by itself.
- **Rescue shell:** your own user's shell, the same reach a signed-in device
  already has through the keyboard. It can be switched off in the Spark tab,
  opening and closing it is logged with the device's name, and closing the
  page hangs it up (whatever ignores that is ended 3 s later). At most 4 at once.
- **Files:** uploads appear only once complete and never overwrite an existing
  file. Downloads are limited to the Downloads folder.
- **Seedreel:** `/seedreel/` needs the token or a device key like everything
  else; the tab's frame gets a cookie instead (HttpOnly, SameSite=Strict, only
  for `/seedreel/`, 12 hours, ends with the device key). The engine gets a
  short list of headers (never the token, cookies or Tailscale's identity),
  `Host: 127.0.0.1`, and `X-Forwarded-By: spark-monitor`; uploads up to 64 MB.
  Its page shares this page's origin, so it is trusted like this page.
- **Screen settings:** resolution and phone mode keep the originals in
  `~/.config/spark-monitor/restore.json` until they're put back, so even a
  crash or `kill -9` can't leave the desktop rotated or enlarged. Only the
  device in control can change them.

## Notes

- **No monitor attached:** run `./headless-display.sh on` (see *Without a
  monitor*). A cheap HDMI dummy plug works too.
- **Tests:** `make test` runs the unit tests; `make test-e2e` runs a real
  server on a virtual screen, driven by headless Chrome (sign-in, viewers,
  lock, watches, replay, the phone screen, the Spark Deck bridge, the picture
  pixel for pixel, Desktop Doctor, monitor input, sharing, search, the
  clipboard history, tile memory, the visible area, handoff, following a
  window, the rescue shell, QR pairing, app shortcuts and the pop-out), with
  stand-ins so the real desktop is never touched.
  `cargo test --release -- --ignored --nocapture` runs the scroll benchmark.
- **Connection log:** `journalctl --user -u spark-monitor` marks connections
  that came through Tailscale (`client 4 connected via Tailscale`).
