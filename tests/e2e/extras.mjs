// Monitor input, Send to Spark, command search, clipboard history, reconnect messages, sound.
import fs from "fs";
import { tab, ticket, check, sleep, B, S, http, done } from "./lib.mjs";
const KEY = process.env.E2E_TOKEN;
const calls = () => fs.existsSync(`${S}/calls.log`) ? fs.readFileSync(`${S}/calls.log`, "utf8") : "";

// ---- monitor input (a stand-in ddcutil: LG FHD, HDMI-1/2 and DisplayPort, showing HDMI-1)
let r = await http("/api/monitor", { token: KEY });
check("monitor: found with its inputs", r.json?.model === "LG FHD" && r.json?.inputs?.length === 3 && r.json?.current === 0x11, r.text.slice(0, 200));
r = await http("/api/monitor/labels", { method: "PUT", token: KEY, body: { labels: { 17: "Spark", 18: "PC" } } });
r = await http("/api/monitor", { token: KEY });
check("monitor: inputs named", r.json?.inputs?.find((i) => i.code === 17)?.label === "Spark" && r.json?.inputs?.find((i) => i.code === 18)?.label === "PC");
r = await http("/api/monitor", { method: "POST", token: KEY, body: { code: 0x12 } });
check("monitor: switched to the PC", r.json?.current === 0x12 && calls().includes("setvcp 60 0x12"));
r = await http("/api/monitor", { method: "POST", token: KEY, body: { code: 0x99 } });
check("monitor: unknown input refused", r.status === 503 && r.text.includes("no such input"), r.text);

// ---- opening links
r = await http("/api/open", { method: "POST", token: KEY, body: { url: "javascript:alert(1)" } });
check("open: only web links", r.status === 400);
r = await http("/api/open", { method: "POST", token: KEY, body: { url: "https://example.com/a" } });
await sleep(300);
check("open: link opened on the Spark", r.status === 200 && calls().includes("xdg-open https://example.com/a"));

const T = await tab();
await T.go("about:blank"); await sleep(200);
await T.go(`${B}/#ticket=${await ticket(KEY)}`); await sleep(3500);

// ---- the Spark tab lists the monitor
await T.ev(`openPanel("spark")`); await sleep(1500);
check("page: monitor in the Spark tab", (await T.J(`$("sp-mon").textContent`)).includes("PC (showing now)"));

// ---- Send to Spark through the service worker (what the phone's share menu does)
await sleep(500);
check("share: service worker in charge", await T.ev(`navigator.serviceWorker.ready.then(() => !!navigator.serviceWorker.controller)`) === true);
await T.ev(`(async () => { const f = new FormData(); f.append("title", "A page"); f.append("text", "look at https://example.com/shared please"); await fetch("/share", { method: "POST", body: f }); })()`);
await T.go("about:blank"); await sleep(200); await T.go(`${B}/#share`); await sleep(3500);
const dlg = await T.J(`[document.querySelector(".dlg h3")?.textContent, document.querySelector(".dlg .what")?.textContent]`);
check("share: dialog offers the shared link", dlg?.[0] === "Send to the Spark" && dlg?.[1]?.includes("A page"), JSON.stringify(dlg));
await T.ev(`[...document.querySelectorAll(".dlg button")].find((b) => b.textContent === "Open on the Spark").click()`); await sleep(800);
check("share: link opened on the Spark", calls().includes("xdg-open https://example.com/shared"));
check("share: inbox emptied", await T.ev(`caches.open("sm-share").then((c) => c.keys()).then((k) => k.length)`) === 0);

// shared files go straight to Downloads
await T.ev(`(async () => { const f = new FormData(); f.append("files", new File(["hello"], "shared-note.txt")); await fetch("/share", { method: "POST", body: f }); })()`);
await T.go("about:blank"); await sleep(200); await T.go(`${B}/#share`); await sleep(4000);
check("share: file saved to Downloads", fs.existsSync(`${S}/home/Downloads/shared-note.txt`));

// ---- a link dropped on the window
await T.ev(`(() => { const dt = new DataTransfer(); dt.setData("text/uri-list", "https://example.com/dropped"); dt.setData("text/plain", "https://example.com/dropped");
  $("screen").dispatchEvent(new DragEvent("drop", { dataTransfer: dt, bubbles: true, cancelable: true })); })()`);
await sleep(300);
check("drop: link dialog", (await T.J(`document.querySelector(".dlg .what")?.textContent`)) === "https://example.com/dropped");
await T.ev(`[...document.querySelectorAll(".dlg button")].find((b) => b.textContent === "Copy to the Spark's clipboard").click()`); await sleep(800);

// ---- clipboard history (the drop above put a link on the Spark's clipboard)
r = await http("/api/clipboard", { token: KEY });
check("clipboard: history has it, with the device", r.json?.list?.[0]?.text === "https://example.com/dropped" && r.json.list[0].from === "Linux computer", JSON.stringify(r.json?.list?.[0]));
await T.ev(`clipHist.open()`); await sleep(500);
check("clipboard: history dialog", (await T.J(`document.querySelector(".clips")?.textContent || ""`)).includes("https://example.com/dropped"));
await T.ev(`document.querySelector(".clips").remove()`);

// ---- command search: Shift twice
const shift = (type) => T.cmd("Input.dispatchKeyEvent", { type, key: "Shift", code: "ShiftLeft", windowsVirtualKeyCode: 16, modifiers: type === "keyDown" ? 8 : 0 });
await shift("keyDown"); await shift("keyUp"); await shift("keyDown"); await shift("keyUp"); await sleep(200);
check("search: Shift twice opens it", await T.J(`!!document.querySelector(".cmdk")`));
await T.cmd("Input.insertText", { text: "image fast" }); await sleep(100);
check("search: finds the command", (await T.J(`document.querySelector(".cmdk .res button")?.firstChild?.textContent`)) === "Image mode: Fast");
await T.cmd("Input.dispatchKeyEvent", { type: "keyDown", key: "Enter", code: "Enter", windowsVirtualKeyCode: 13 }); await sleep(300);
check("search: Enter runs it", await T.J(`[!document.querySelector(".cmdk"), $("mode").value]`).then((v) => v[0] && v[1] === "50"));
await T.ev(`$("mode").value = "auto"; $("mode").dispatchEvent(new Event("change"))`);

// ---- reconnecting: says why, comes back by itself
const why = await T.ev(`lost.diagnose(false).then(() => lost.why)`);
check("reconnect: nothing wrong while the server answers", why == null, String(why));
await T.ev(`ws.close()`); await sleep(300);
const msg = await T.J(`$("banner-msg").textContent`);
check("reconnect: banner while away", msg.includes("Reconnecting"), msg);
await sleep(2500);
check("reconnect: back by itself", await T.J(`ws.readyState === 1 && $("banner").hidden`));

// ---- reloading with the Files panel open (it broke the page before)
await T.ev(`if ($("panel").hidden || settings.tab !== "files") openPanel("files")`); await sleep(300);
await T.go(`${B}/`); await sleep(2500);
check("reload with Files open: page works", await T.J(`[$("panel").hidden, settings.tab, $("files").children.length > 0 || $("files").textContent !== undefined, ws.readyState]`).then((v) => v[0] === false && v[1] === "files" && v[3] === 1));

// ---- sound: remembered, back on at the first tap after a reload
await T.ev(`audio.toggle()`); await sleep(300);
check("sound: remembered", await T.J(`JSON.parse(localStorage.getItem("sm-settings")).audio`) === true);
await T.go(`${B}/`); await sleep(3000);
check("sound: off until a tap", await T.J(`audio.on`) === false);
await T.cmd("Input.dispatchMouseEvent", { type: "mousePressed", x: 800, y: 500, button: "left", clickCount: 1 });
await T.cmd("Input.dispatchMouseEvent", { type: "mouseReleased", x: 800, y: 500, button: "left", clickCount: 1 });
await sleep(500);
check("sound: back on after the first tap", await T.J(`audio.on`) === true);
await T.ev(`audio.toggle()`);

check("no page errors", T.logs.length === 0, T.logs.join(" | "));
await T.close();
done();
