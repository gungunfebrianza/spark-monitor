// HTTP API: sign-in (device keys, tickets), settings, lock, thumbnails, area watches, alert buttons.
import fs from "fs";
import { S, check, http, ntfy, sleep, done } from "./lib.mjs";

let r = await http("/api/session", { method: "POST", token: process.env.E2E_TOKEN, body: { name: "Mac" } });
check("master token → device key", r.status === 200 && r.json.key?.length === 48 && r.json.name === "Mac");
const KEY = r.json.key;
fs.writeFileSync(`${S}/key`, KEY);
check("device key works", (await http("/api/devices", { token: KEY })).status === 200);
check("a device key cannot make keys", (await http("/api/session", { method: "POST", token: KEY, body: {} })).status === 401);
const t0 = Date.now();
check("wrong key refused, slowly", (await http("/api/devices", { token: "nope" })).status === 401 && Date.now() - t0 >= 450);

r = await http("/api/ticket", { method: "POST", token: KEY, body: { kind: "login" } });
const T = r.json.ticket;
r = await http("/api/session", { method: "POST", body: { ticket: T, name: "Android phone" } });
check("login ticket → device key", r.status === 200 && r.json.name === "Android phone");
check("a ticket works once", (await http("/api/session", { method: "POST", body: { ticket: T } })).status === 401);
const dev = (await http("/api/devices", { token: KEY })).json;
check("devices listed without secrets", dev.keys.length >= 2 && dev.keys.every((k) => !("key" in k)));

fs.mkdirSync(`${process.env.HOME}/Downloads`, { recursive: true });
fs.writeFileSync(`${process.env.HOME}/Downloads/x.txt`, "hello\n");
r = await http("/api/ticket", { method: "POST", token: KEY, body: { kind: "download", name: "x.txt" } });
const D = r.json.ticket;
check("download ticket", (await http(`/api/files/download?ticket=${D}`)).text === "hello\n");
check("download ticket works once", (await http(`/api/files/download?ticket=${D}`)).status === 401);
check("download ticket only for files in Downloads", (await http("/api/ticket", { method: "POST", token: KEY, body: { kind: "download", name: ".." } })).status === 400);

r = await http("/api/settings", { token: KEY });
check("settings", r.json.settings.memoryGuard === true && r.json.guard.capBytes > 0, JSON.stringify(r.json.guard));
r = await http("/api/settings", { method: "PUT", token: KEY, body: { ...r.json.settings, guardGb: 64, lockAfterMin: 1 } });
check("memory cap applied (stand-in systemctl)", r.json.guard.capBytes === 64 * 2 ** 30 && fs.readFileSync(`${S}/calls.log`, "utf8").includes("MemoryMax=64G"));
check("lock", (await http("/api/lock", { method: "POST", token: KEY, body: { lock: true } })).json?.locked === true);
check("unlock", (await http("/api/lock", { method: "POST", token: KEY, body: { lock: false } })).json?.locked === false);

r = await fetch(`${process.env.E2E_URL}/api/thumb?w=320`, { headers: { "X-Token": KEY } });
const jpg = Buffer.from(await r.arrayBuffer());
check("thumbnail", r.ok && jpg[0] === 0xff && jpg[1] === 0xd8 && jpg.length > 500);
r = await http("/api/snap", { method: "POST", token: KEY });
check("snapshot saved for Ask Claude", fs.existsSync(r.json?.path || "/nonexistent"));

// Area watches: the counter on the target window stops after 15 s; the quiet box changes when told.
await http("/api/watch", { method: "POST", token: KEY, body: { x: 100, y: 300, w: 600, h: 120, mode: "change", label: "Counter box" } });
await sleep(7000);
check("watch: 'changes' fires", ntfy().some((n) => n.title === "Counter box changed"), JSON.stringify(ntfy().map((n) => n.title)));

r = await http("/api/alerts/test", { method: "POST", token: KEY });
const test = ntfy().find((n) => n.title === "spark-monitor test");
check("alert with buttons, no token inside", !!test && test.actions.length === 2 && !JSON.stringify(test).includes(KEY) && !JSON.stringify(test).includes(process.env.E2E_TOKEN));
const btn = test.actions.find((a) => a.action === "http");
check("alert button works once", (await fetch(btn.url, { method: "POST" })).ok && !(await fetch(btn.url, { method: "POST" })).ok);
await sleep(500);
check("button answered on the phone", ntfy().some((n) => n.title === "Buttons work"));
const tk = new URL(test.click).hash.split("=")[1];
check("tapping the alert signs in", (await http("/api/session", { method: "POST", body: { ticket: tk } })).status === 200);
done();
