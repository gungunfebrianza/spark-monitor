import { tab, ticket, check, failed, sleep, B, S, key } from "./lib.mjs";
import fs from "fs";
const KEY = key();

const A = await tab();
await A.go("about:blank"); await sleep(200); await A.ev("localStorage.clear()");
await A.go(`${B}/#token=${process.env.E2E_TOKEN}`); await sleep(3000);
check("A: master token traded for a device key", await A.J(`[localStorage.getItem("sm-kind"), localStorage.getItem("sm-token") !== "${process.env.E2E_TOKEN}", location.hash]`).then((v) => v[0] === "key" && v[1] && v[2] === ""));
check("A: connected with control", await A.J("[control, ctlInfo.list.length]").then((v) => v[0] === true && v[1] === 1));

const P = await tab({ mobile: true, embed: true, w: 412, h: 860 });
await P.go("about:blank"); await sleep(200); await P.ev("localStorage.clear()");
await P.go(`${B}/#ticket=${await ticket(KEY)}`); await sleep(3500);
check("P: ticket sign-in", await P.J(`localStorage.getItem("sm-kind")`) === "key");
check("P: newest takes control (A idle)", await P.J("control") === true && await A.J("control") === false);
const list = await A.J("ctlInfo.list.map(v => v.name)");
check("viewer names", list.includes("Linux computer") && list.includes("Android phone (Spark Deck)"), JSON.stringify(list));
check("A: tag names the holder", (await A.J(`$("ctl").textContent`)).includes("Android phone (Spark Deck) has control"));
check("P: Monitor button is Spark when embedded", await P.J(`$("b-monitor").textContent.trim()`) === "Spark");
const posts = await P.J("__posts");
check("P: bridge visible/fullscreen posts", posts.some((m) => m.t === "fullscreen"), JSON.stringify(posts).slice(0, 200));

// P is busy (input); a third device joins and only watches
for (let i = 0; i < 5; i++) { await P.ev(`send({t:"m", x:${100 + i * 10}, y:200})`); await sleep(50); }
const C = await tab();
await C.go("about:blank"); await sleep(200); await C.ev("localStorage.clear()");
await C.go(`${B}/#ticket=${await ticket(KEY)}`); await sleep(3000);
check("C: joins watching while P is busy", await C.J("control") === false && await P.J("control") === true);
check("C: told who is using it", (await C.J(`[...document.querySelectorAll(".toast")].map(t=>t.textContent).join("|")`)).includes("is using the desktop"));

// give: P hands control to C
const cId = await C.J("ctlInfo.you");
await P.ev(`send({t:"give", to:${cId}})`); await sleep(500);
check("give: C has control", await C.J("control") === true && await P.J("control") === false);
check("give: C told", (await C.J(`[...document.querySelectorAll(".toast")].map(t=>t.textContent).join("|")`)).includes("handed you the desktop"));

// Spark tab on the desktop
await C.ev(`openPanel("spark")`); await sleep(1200);
await C.shot("d-spark.png");
const sp = await C.J(`[$("sp-viewers").children.length, $("sp-keys").children.length, $("sp-watches").textContent, $("sp-guard").value, $("sp-lockmin").value]`);
check("Spark tab renders", sp[0] === 3 && sp[1] >= 3, JSON.stringify(sp));

// kick A from C
const aId = await A.J("ctlInfo.you");
await C.ev(`send({t:"kick", id:${aId}})`); await sleep(1200);
check("kick: A disconnected and stays so", (await A.J(`$("banner-msg").textContent`)).includes("disconnected") && await A.J("ws.readyState") === 3);
check("kick: viewers 2", await C.J("viewers") === 2);

// lock: (stand-in loginctl) the page shows Unlock
fs.writeFileSync(`${S}/locked`, "yes\n");
await sleep(5000);
check("locked banner", (await P.J(`$("banner-msg").textContent`)) === "The Spark is locked." && await P.J(`$("banner-btn").textContent`) === "Unlock");
await P.ev(`$("banner-btn").click()`); await sleep(800);
check("unlock from the phone", fs.readFileSync(`${S}/locked`, "utf8").trim() === "no" && await P.J(`$("banner").hidden`) === true);
check("haptic on unlock", (await P.J("__posts")).some((m) => m.t === "haptic"));

// bridge: copy and paste through the app
await P.ev(`send({t:"take"})`); await sleep(400);
await P.ev(`pasteFromDevice()`); await sleep(500);
await P.ev(`copyFromSpark()`); await sleep(1200);
const cp = (await P.J("__posts")).filter((m) => m.t === "copy");
check("bridge paste then copy", cp.length && cp[cp.length - 1].text === "hello from the phone", JSON.stringify(cp).slice(0, 200));

// downloads open in the phone's browser with a one-time link
await P.ev(`bridge.download("x.txt")`); await sleep(600);
const op = (await P.J("__posts")).find((m) => m.t === "open");
check("bridge download link", !!op && /ticket=/.test(op.url) && !op.url.includes("token"), op?.url);
if (op) { const r = await fetch(op.url); check("download link works once", r.ok && (await r.text()).trim() === "hello" && !(await fetch(op.url)).ok); }

// ask Claude
await P.ev(`$("i-ask").click()`); await sleep(1500);
const ask = (await P.J("__posts")).find((m) => m.t === "ask");
check("ask Claude posts a screenshot path", !!ask && fs.existsSync(ask.path), ask?.path);

// Spark tab on the phone
await P.ev(`$("b-monitor").click()`); await sleep(1500);
await P.shot("m-spark.png");
await P.ev(`$("panel").querySelector(".body:not([hidden])").scrollTop = 99999`); await sleep(300);
await P.shot("m-spark2.png");
await P.ev(`closePanel()`);

// mark an area with the dialog
await P.ev(`regionSel.ask(100, 300, 600, 120)`); await sleep(300);
await P.shot("m-watch-dlg.png");
await P.ev(`$("rw-label").value = "Run 7"; document.querySelector(".dlg .btnrow button:last-child").click()`); await sleep(700);
const wl = await (await fetch(`${B}/api/watch`, { headers: { "X-Token": KEY } })).json();
check("watch added from the page", wl.list.some((w) => w.label === "Run 7"), JSON.stringify(wl).slice(0, 200));

// replay
await P.ev(`replay.open()`); await sleep(1500);
check("replay opens", await P.J(`!!document.getElementById("replay") && replay.frames.length > 0`), String(await P.J("replay.frames.length")));
await P.shot("m-replay.png");
await P.ev(`replay.close()`);

// landscape
await P.cmd("Page.bringToFront");
await P.cmd("Emulation.setDeviceMetricsOverride", { width: 860, height: 412, deviceScaleFactor: 2, mobile: true, screenWidth: 860, screenHeight: 412, screenOrientation: { type: "landscapePrimary", angle: 90 } });
await sleep(800);
{ const v = await P.J(`[document.body.className, getComputedStyle($("bar")).display, getComputedStyle($("landbtn")).display, matchMedia("(orientation: landscape)").matches]`); check("landscape hides the bar", v[0].includes("land") && v[1] === "none" && v[2] === "block", JSON.stringify(v)); }
await P.shot("m-land.png");
await P.cmd("Emulation.setDeviceMetricsOverride", { width: 412, height: 860, deviceScaleFactor: 2, mobile: true, screenWidth: 412, screenHeight: 860, screenOrientation: { type: "portraitPrimary", angle: 0 } });
await sleep(500);

// zoom remembered across reloads
await P.ev(`touch.zoomTo(2.5, {x: 200, y: 300}, {x: 200, y: 300}); layout()`); await sleep(800);
await P.go(`${B}/`); await sleep(3500);
check("zoom remembered", await P.J("touch.zoom") === 2.5, String(await P.J("touch.zoom")));

// a newer page is served: the open page reloads itself
await C.ev(`window.__mark = 1; onText({t: "features", build: "something-new"})`); await sleep(2500);
check("reload on new build", await C.J("window.__mark") !== 1);

for (const t of [A, P, C]) if (t.logs.length) console.log("console:", t.logs.join("\n  "));
await A.close(); await C.close(); await P.close();
console.log(failed() ? `${failed()} FAILED` : "all passed");
process.exit(failed() ? 1 : 0);
