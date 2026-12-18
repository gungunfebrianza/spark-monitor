// Seedreel: the /seedreel/ proxy, the tab, and 🔔 on a job, against a small stand-in engine
// (never the real one: run.sh gives the server a port of its own, E2E_ENGINE_PORT).
import http from "http";
import { spawn } from "child_process";
import { tab, ticket, check, http as get, ntfy, sleep, done, B } from "./lib.mjs";

const PORT = Number(process.env.E2E_ENGINE_PORT);
let r = await get("/api/session", { method: "POST", token: process.env.E2E_TOKEN, body: { name: "Seedreel test" } });
const KEY = r.json.key;

r = await get("/seedreel/engine/status", { token: KEY });
check("no engine: 502 with the hint", r.status === 502 && r.json?.error?.fix === "npx seedreel serve", r.text.slice(0, 120));
r = await get("/api/seedreel", { token: KEY });
check("no engine: the tab says so", r.status === 200 && r.json.running === false && r.json.hint.includes("npx seedreel serve"));

// The stand-in: a page that asks its status by a relative link, a status, jobs, events, an echo.
const job = spawn("sleep", ["120"], { stdio: "ignore" });
const seen = [];
const engine = http.createServer((req, res) => {
  seen.push({ url: req.url, headers: req.headers });
  const send = (data, type = "application/json", more = {}) => { res.writeHead(200, { "Content-Type": type, ...more }); res.end(type === "application/json" ? JSON.stringify({ protocol: 1, ok: true, data, warnings: [], error: null }) : data); };
  const alive = job.exitCode === null && job.signalCode === null;
  if (req.url === "/") return send(`<!doctype html><div id="s">…</div><script>fetch("engine/status").then((r) => r.json()).then((j) => { document.getElementById("s").textContent = "you: " + j.data.you; });</script>`, "text/html", { "X-Frame-Options": "SAMEORIGIN" });
  if (req.url === "/engine/status") return send({ notify: false, jobs: { running: alive ? 1 : 0 }, you: req.headers["x-forwarded-by"] === "spark-monitor" ? "spark-monitor" : "this machine" });
  if (req.url.startsWith("/engine/jobs")) return send({ jobs: [{ id: "e1test", op: "render", target: "demo", state: alive ? "running" : "finished", pid: job.pid }] });
  if (req.url === "/engine/events") {
    res.writeHead(200, { "Content-Type": "text/event-stream" });
    res.write("event: job\ndata: 1\n\n");
    setTimeout(() => { res.write("event: job\ndata: 2\n\n"); res.end(); }, 400);
    return;
  }
  let n = 0; req.on("data", (c) => (n += c.length)); req.on("end", () => send({ method: req.method, url: req.url, headers: req.headers, bytes: n }));
});
await new Promise((ok) => engine.listen(PORT, "127.0.0.1", ok));

check("signed out: refused", (await get("/seedreel/engine/status")).status === 401);
r = await get("/seedreel/engine/status", { token: KEY });
check("signed in: the engine answers, and knows it's spark-monitor", r.status === 200 && r.json.data.you === "spark-monitor", r.text.slice(0, 120));

r = await fetch(`${B}/seedreel/engine/echo?token=${KEY}&x=1`, { method: "POST", body: "hello",
  headers: { "X-Token": KEY, Cookie: "a=b", Authorization: "Bearer nope", "Content-Type": "text/plain", Range: "bytes=0-1", "Last-Event-ID": "7" } });
const e = (await r.json()).data;
check("what reaches the engine", e.url === "/engine/echo?x=1" && e.bytes === 5 && e.headers.host === `127.0.0.1:${PORT}` && e.headers["x-forwarded-by"] === "spark-monitor"
  && e.headers.range === "bytes=0-1" && e.headers["last-event-id"] === "7" && !e.headers["x-token"] && !e.headers.cookie && !e.headers.authorization, JSON.stringify(e.headers));

const t0 = Date.now();
r = await fetch(`${B}/seedreel/engine/events`, { headers: { "X-Token": KEY, Accept: "text/event-stream" } });
const rd = r.body.getReader();
const first = new TextDecoder().decode((await rd.read()).value);
const t1 = Date.now() - t0;
let rest = ""; for (;;) { const c = await rd.read(); if (c.done) break; rest += new TextDecoder().decode(c.value); }
check("events stream one at a time", first.includes("data: 1") && t1 < 350 && rest.includes("data: 2"), `first after ${t1} ms`);

// The tab: the engine's page in a frame, signed in by the tab's cookie (desktop, then the phone in Spark Deck).
for (const [name, opts] of [["desktop", {}], ["phone", { mobile: true, embed: true, w: 412, h: 860 }]]) {
  const T = await tab(opts);
  await T.go("about:blank"); await sleep(200); await T.ev("localStorage.clear()");
  await T.go(`${B}/#ticket=${await ticket(KEY)}`); await sleep(3000);
  await T.ev(`openPanel("seedreel")`); await sleep(2000);
  const v = await T.J(`[$("sr-frame").hidden, $("sr-frame").contentDocument?.getElementById("s")?.textContent, document.cookie.includes("sm_seedreel")]`);
  check(`${name}: the Seedreel tab shows the engine's page`, v[0] === false && v[1] === "you: spark-monitor" && v[2] === false, JSON.stringify(v));
  check(`${name}: no page errors`, T.logs.length === 0, T.logs.join(" | "));
  await T.ev(`openPanel("files")`); await sleep(300);
  check(`${name}: leaving the tab closes the page`, await T.J(`$("sr-frame").src`) === "about:blank");
  T.close();
}

// 🔔 by itself: Seedreel sends no notices (notify: false), so the job is watched, and its end told.
let w = null;
for (let i = 0; i < 50 && !w; i++) {
  await sleep(1000);
  w = (await get("/api/alerts", { token: KEY })).json?.watch?.find((x) => x.pid === job.pid);
}
check("a running job gets 🔔 by itself", w?.name === "Seedreel render demo, job e1test", JSON.stringify(w));
job.kill();
let told = null;
for (let i = 0; i < 20 && !told; i++) { await sleep(1000); told = ntfy().find((m) => m.title?.startsWith("Seedreel render demo, job e1test")); }
check("its end is told, by name", told?.title === "Seedreel render demo, job e1test ended" && told.message.includes("The job finished"), JSON.stringify(told));

engine.close();
done();
