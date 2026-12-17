// Tile memory, the visible area, picking up on another device, follow a window, the rescue shell,
// pairing by QR code, the app icon's shortcuts and the pop-out.
import fs from "fs";
import { spawn } from "child_process";
import { tab, ticket, check, sleep, B, S, http, done } from "./lib.mjs";
const KEY = process.env.E2E_TOKEN;
const DISPLAY = process.env.E2E_DISPLAY;
const calls = () => fs.existsSync(`${S}/calls.log`) ? fs.readFileSync(`${S}/calls.log`, "utf8") : "";
const serverLog = () => fs.readFileSync(`${S}/server.log`, "utf8");

// A small window on the test screen (no window manager there), and a way to close it.
function xwin(geom, text) {
  const p = spawn("xmessage", ["-geometry", geom, text], { env: { ...process.env, DISPLAY }, stdio: "ignore" });
  return { close: () => p.kill() };
}
// Count the picture bytes a page receives (binary WebSocket messages only).
// Also counts tiles drawn from the tile cache ("loads", see capture.rs frame_message).
const countBytes = `(() => { const om = ws.onmessage; window.__bin = 0; window.__loads = 0;
  ws.onmessage = (e) => { if (typeof e.data !== "string") { window.__bin += e.data.byteLength;
    if (new Uint8Array(e.data)[0] === 1) { const dv = new DataView(e.data); let off = 3 + dv.getUint16(1, true) * 12; const n = dv.getUint16(off, true); off += 2;
      for (let i = 0; i < n; i++) off += 12 + dv.getUint32(off + 8, true);
      if (off < e.data.byteLength) window.__loads += dv.getUint16(off, true); } } om(e); }; return true; })()`;
// The screen as a page shows it, as the mean brightness of each 64x64 tile.
const signature = `(async () => { const bm = await paint.peek(0, 0, W, H); const c = new OffscreenCanvas(W, H).getContext("2d");
  c.drawImage(bm, 0, 0); const d = c.getImageData(0, 0, W, H).data, out = [];
  for (let ty = 0; ty < H; ty += 64) for (let tx = 0; tx < W; tx += 64) { let s = 0, n = 0;
    for (let y = ty; y < Math.min(H, ty + 64); y += 4) for (let x = tx; x < Math.min(W, tx + 64); x += 4) { const o = (y * W + x) * 4; s += d[o] + d[o + 1] + d[o + 2]; n++; }
    out.push(s / n / 3); } return out; })()`;
const sig = (T) => T.ev(`(async () => JSON.stringify(await ${signature}))()`).then((v) => { try { return JSON.parse(v); } catch { return v; } });
const sigDiff = (a, b) => Array.isArray(a) && Array.isArray(b) && a.length === b.length ? Math.max(...a.map((v, i) => Math.abs(v - b[i]))) : 999;
const open = async (T, url, wait = 3500) => { await T.go("about:blank"); await sleep(200); await T.go(url); await sleep(wait); };

// ---- two computers: one with tile memory, one without (?cache=0)
const D = await tab({ window: true }), N = await tab({ window: true });
await open(N, `${B}/?cache=0#ticket=${await ticket(KEY)}`);
await open(D, `${B}/#ticket=${await ticket(KEY)}`);
for (const T of [D, N]) await T.ev(`settings.mode = "70"; settings.modeChosen = true; save(); $("mode").value = "70"; applyMode(); true`);
// D is in control; it is "used" now, so it keeps control for 30 s (the handoff check below).
await D.ev(`send({ t: "m", x: 40, y: 40 }); true`);
const t0 = Date.now();
check("tile memory: asked for", await D.J(`paint.cacheSlots`) === 1024 && await N.J(`paint.cacheSlots`) === 0);

// ---- tile memory: a window that comes and goes costs almost nothing the second time
await sleep(1500);
await D.ev(countBytes); await N.ev(countBytes);
for (let i = 0; i < 3; i++) {
  const w = xwin("700x320+300+520", `spark-monitor tile memory test ${"=".repeat(30)}`);
  await sleep(1500);
  w.close();
  await sleep(1500);
}
const [withCache, without] = [await D.J(`window.__bin`), await N.J(`window.__bin`)];
check("tile memory: less data when windows come back", withCache > 0 && withCache < without * 0.6, `${withCache} vs ${without} bytes`);
// The window's 72 tiles, and the 72 under it, come from the cache on every return after the first.
const loads = await D.J(`window.__loads`);
check("tile memory: returning tiles come from the cache", loads >= 250 && await N.J(`window.__loads`) === 0, `${loads} tiles`);
check("tile memory: both pages show the same picture", sigDiff(await sig(D), await sig(N)) < 3);

// ---- the app icon's shortcuts
{
  await http("/api/monitor/labels", { method: "PUT", token: KEY, body: { labels: { 17: "Spark", 18: "PC" } } });
  const m = await (await fetch(`${B}/manifest.webmanifest`)).json();
  const urls = (m.shortcuts || []).map((s) => s.url);
  check("shortcuts: in the manifest", urls.includes("/#do=unlock") && urls.includes("/#do=screenshot") && urls.includes("/#do=restart-desktop"), JSON.stringify(urls));
  check("shortcuts: one per named monitor input", m.shortcuts.some((s) => s.short_name === "Monitor: PC" && s.url === "/#do=monitor:18"));
  const before = (calls().match(/setvcp 60 0x11/g) || []).length;
  await open(N, `${B}/?cache=0#do=monitor:17`, 4000);
  check("shortcuts: #do=monitor runs once connected", (calls().match(/setvcp 60 0x11/g) || []).length === before + 1);
  check("shortcuts: and leaves the address clean", await N.J(`location.hash`) === "");
}

// ---- rescue shell
{
  await D.ev(`shell.open()`); await sleep(2500);
  check("shell: terminal opened", await D.J(`!!document.querySelector(".term .xterm") && !!shell.term`));
  await D.ev(`shell.term.input("echo sm-$((40+2)); tty\\r"); true`); await sleep(1500);
  const lines = await D.J(`(() => { const b = shell.term.buffer.active, out = []; for (let i = 0; i < b.length; i++) out.push(b.getLine(i).translateToString(true)); return out; })()`);
  // (Never printed when it passes: the prompt names this machine and its user.)
  const ran = Array.isArray(lines) && lines.some((l) => l.trim() === "sm-42");
  check("shell: runs commands", ran, ran ? "" : JSON.stringify(lines).slice(0, 300));
  check("shell: on a real terminal", lines.some((l) => /^\/dev\/pts\/\d+/.test(l.trim())));
  check("shell: keys stay in the terminal", await D.J(`inRemote({ target: document.querySelector(".term .xterm") })`) === false);
  await D.ev(`shell.term.input("exit\\r"); true`); await sleep(1500);
  const after = await D.J(`(() => { const b = shell.term.buffer.active, out = []; for (let i = 0; i < b.length; i++) out.push(b.getLine(i).translateToString(true)); return out.join("\\n"); })()`);
  check("shell: says when it ended", /the shell ended, code 0/.test(after));
  await D.ev(`[...document.querySelectorAll(".term button")].find((b) => b.textContent === "Close").click()`); await sleep(500);
  check("shell: logged without secrets", /shell opened from /.test(serverLog()) && /shell from .* closed/.test(serverLog()) && !serverLog().includes(KEY));
  // Turned off in the Spark tab: refused.
  const s = (await http("/api/settings", { token: KEY })).json.settings;
  await http("/api/settings", { method: "PUT", token: KEY, body: { ...s, shell: false } });
  const refused = await new Promise((res) => {
    const w = new WebSocket(`${B.replace("http", "ws")}/api/shell?token=${KEY}`);
    w.onopen = () => { w.close(); res(false); }; w.onerror = () => res(true);
  });
  check("shell: refused when turned off", refused);
  await http("/api/settings", { method: "PUT", token: KEY, body: { ...s, shell: true } });
  const nokey = await new Promise((res) => {
    const w = new WebSocket(`${B.replace("http", "ws")}/api/shell?token=nope`);
    w.onopen = () => { w.close(); res(false); }; w.onerror = () => res(true);
  });
  check("shell: refused without a key", nokey);
}

// ---- pick up where you left off: a phone opening after the computer was used a little while ago
await sleep(Math.max(0, t0 + 31000 - Date.now()));
const M = await tab({ mobile: true, w: 412, h: 915, window: true });
await open(M, `${B}/#ticket=${await ticket(KEY)}`, 4500);
await M.ev(`settings.mode = "70"; settings.modeChosen = true; save(); $("mode").value = "70"; applyMode(); true`);
check("handoff: the phone took control", await M.J(`control`) === true);
check("handoff: says where it picked up", (await M.J(`document.body.innerText`)).includes("Picked up from"));
check("handoff: opened zoomed on the pointer", await M.J(`touch.zoom`) > 2);

// ---- zoomed in: only the visible part is sent
{
  await M.ev(`touch.zoom = 4; touch.panX = 0; touch.panY = 0; layout(); true`); await sleep(800);
  const v = await M.J(`JSON.parse(roi.sent)`);
  // A tall phone at 4x shows the left third of the screen, all the way down (plus a margin).
  check("view: the phone says what it shows", v && v.x === 0 && v.y === 0 && v.w < 1920 / 2, JSON.stringify(v));
  await sleep(1500);
  const [m0, d0] = [await M.J(`drawn`), await D.J(`drawn`)];
  const w = xwin("500x200+1350+800", "out of view");
  await sleep(2000);
  const [m1, d1] = [await M.J(`drawn`), await D.J(`drawn`)];
  check("view: a change out of view isn't sent", m1 === m0 && d1 > d0, `phone ${m1 - m0} frames, computer ${d1 - d0}`);
  await M.ev(`touch.zoom = 1; layout(); true`); await sleep(1500);
  check("view: zooming out brings it", await M.J(`drawn`) > m1 && sigDiff(await sig(M), await sig(D)) < 3);
  w.close();
}

// ---- follow a window
{
  const w = xwin("400x200+1200+600", "follow me");
  await sleep(1200);
  const r = await http("/api/windows/at?x=1300&y=700", { token: KEY });
  check("follow: finds the window under a point", r.status === 200 && Math.abs(r.json?.x - 1200) <= 2 && Math.abs(r.json?.w - 400) <= 2 && r.json?.title === "xmessage", r.text);
  check("follow: nothing under an empty point", (await http("/api/windows/at?x=5000&y=5000", { token: KEY })).status === 404);
  // Tap it on the phone.
  await M.ev(`follow.pick(); true`); await sleep(300);
  await M.ev(`(() => { const r = canvas.getBoundingClientRect(), k = r.width / W;
    document.getElementById("region").dispatchEvent(new PointerEvent("pointerup", { bubbles: true, clientX: r.left + 1300 * k, clientY: r.top + 700 * k })); return true; })()`);
  await sleep(1200);
  const f = await M.J(`[follow.win && follow.win.id, touch.zoom, !$("followchip").hidden, $("followchip").textContent]`);
  check("follow: the phone frames the window", f[0] === r.json?.id && f[1] > 1.5 && f[2] && f[3].includes("xmessage"), JSON.stringify(f));
  const centre = await M.J(`(() => { const s = touch.fitScale() * touch.zoom; return [(view.clientWidth / 2 - touch.panX) / s, (view.clientHeight / 2 - touch.panY) / s]; })()`);
  check("follow: centred on it", Math.abs(centre[0] - 1400) < 40 && Math.abs(centre[1] - 700) < 40, JSON.stringify(centre));
  w.close(); await sleep(1800);
  check("follow: stops when the window closes", await M.J(`follow.win`) === null && await M.J(`$("followchip").hidden`) === true);
}

// ---- pair a phone with a QR code
{
  let r = await http("/api/ticket", { method: "POST", token: KEY, body: { kind: "pair", base: "javascript:alert(1)" } });
  check("pair: only web addresses", r.status === 400);
  await D.ev(`pair.open()`); await sleep(1500);
  const q = await D.J(`[document.querySelector(".pair svg") ? document.querySelector(".pair svg").getAttribute("viewBox") || "svg" : null, document.querySelector(".pair").innerText]`);
  check("pair: shows a QR code", !!q[0] && /Expires in (5:00|4:5\d)/.test(q[1]), JSON.stringify(q));
  // What the QR code says, as a phone would read it.
  r = await http("/api/ticket", { method: "POST", token: KEY, body: { kind: "pair", base: B } });
  check("pair: the code is a sign-in link to this address", r.json?.url?.startsWith(`${B}/#ticket=`) && r.json?.svg?.includes("<svg"));
  const P = await tab({ mobile: true, w: 412, h: 915 });
  await P.ev(`localStorage.clear(); true`);
  await open(P, r.json.url, 4000);
  check("pair: the phone is signed in", (await P.J(`[localStorage.getItem("sm-kind"), ws && ws.readyState]`))?.join() === "key,1");
  await sleep(2500);
  check("pair: the computer sees it arrive", /✓ .* is signed in/.test(await D.J(`document.querySelector(".pair").innerText`)));
  await D.ev(`[...document.querySelectorAll(".pair button")].find((b) => b.textContent === "Done").click()`);
  check("pair: a code works once", (await http("/api/session", { method: "POST", body: { ticket: r.json.ticket } })).status === 401);
  P.close();
}

// ---- pop out (Document Picture-in-Picture)
{
  const can = await D.J(`pip.can()`);
  if (can) {
    await D.ev(`pip.open()`); await sleep(1500);
    const p = await D.J(`[!!pip.win, pip.ctx && [...pip.ctx.getImageData(50, 50, 1, 1).data].slice(0, 3)]`);
    check("pop-out: a window with the screen in it", p[0] && Array.isArray(p[1]) && p[1].some((v) => v > 10), JSON.stringify(p));
    check("pop-out: the whole screen is sent meanwhile", await D.J(`roi.rect()`) === null);
    await D.ev(`pip.close(); true`);
    check("pop-out: closed", await D.J(`pip.win`) === null);
  } else check("pop-out: hidden where the browser can't", await D.J(`$("b-pip").hidden && $("i-pip").hidden`) === true);
}

for (const [n, T] of [["computer", D], ["second computer", N], ["phone", M]]) check(`no page errors (${n})`, T.logs.length === 0, T.logs.join(" | ").slice(0, 400));
check("the server didn't panic", !serverLog().includes("panicked"));
done();
