import fs from "fs";
export const S = process.env.E2E_DIR;
export const B = `http://127.0.0.1:${process.env.E2E_PORT}`;
export const sleep = (ms) => new Promise((r) => setTimeout(r, ms));
// A page in a new tab, or (window: true) in a window of its own: a background tab is hidden,
// and the page pauses its picture when hidden.
async function newTarget(window) {
  const cdp = `http://127.0.0.1:${process.env.E2E_CDP}`;
  if (!window) return (await fetch(`${cdp}/json/new?about:blank`, { method: "PUT" })).json();
  const v = await (await fetch(`${cdp}/json/version`)).json();
  const b = new WebSocket(v.webSocketDebuggerUrl); await new Promise((r) => (b.onopen = r));
  const res = await new Promise((r) => { b.onmessage = (e) => { const m = JSON.parse(e.data); if (m.id === 1) r(m); };
    b.send(JSON.stringify({ id: 1, method: "Target.createTarget", params: { url: "about:blank", newWindow: true } })); });
  b.close();
  return (await (await fetch(`${cdp}/json/list`)).json()).find((t) => t.id === res.result.targetId);
}
export async function tab({ mobile = false, embed = false, w = 1600, h = 900, window = false } = {}) {
  const t = await newTarget(window);
  const ws = new WebSocket(t.webSocketDebuggerUrl); await new Promise((r) => (ws.onopen = r));
  let id = 0; const pend = new Map(), logs = [];
  ws.onmessage = (e) => { const m = JSON.parse(e.data); if (m.id && pend.has(m.id)) { pend.get(m.id)(m); pend.delete(m.id); }
    if (m.method === "Runtime.exceptionThrown") logs.push("EXC " + JSON.stringify(m.params.exceptionDetails).slice(0, 500));
    if (m.method === "Runtime.consoleAPICalled" && ["error"].includes(m.params.type)) logs.push(m.params.args.map((a) => a.value ?? a.description).join(" ").slice(0, 300)); };
  const cmd = (method, params = {}) => new Promise((r) => { const i = ++id; pend.set(i, r); ws.send(JSON.stringify({ id: i, method, params })); });
  const ev = async (x) => { const r = await cmd("Runtime.evaluate", { expression: x, awaitPromise: true, returnByValue: true, userGesture: true }); return r.result?.result?.value ?? r.result?.exceptionDetails?.exception?.description; };
  const J = async (x) => { const v = await ev(`JSON.stringify(${x})`); try { return JSON.parse(v); } catch { return v; } };
  await cmd("Runtime.enable"); await cmd("Page.enable");
  if (mobile) {
    await cmd("Emulation.setDeviceMetricsOverride", { width: w, height: h, deviceScaleFactor: 2, mobile: true, screenWidth: w, screenHeight: h });
    await cmd("Emulation.setTouchEmulationEnabled", { enabled: true, maxTouchPoints: 5 });
    await cmd("Emulation.setUserAgentOverride", { userAgent: "Mozilla/5.0 (Linux; Android 14; SM-A075F) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0 Mobile Safari/537.36" });
  } else await cmd("Emulation.setDeviceMetricsOverride", { width: w, height: h, deviceScaleFactor: 1, mobile: false });
  if (embed) await cmd("Page.addScriptToEvaluateOnNewDocument", { source: `
    window.__posts = [];
    window.ReactNativeWebView = { postMessage(s) { const m = JSON.parse(s); window.__posts.push(m);
      if (m.t === "paste") setTimeout(() => window.smBridge({ id: m.id, text: "hello from the phone" }), 50); } };` });
  const shot = async (f) => { const r = await cmd("Page.captureScreenshot", { format: "png" }); fs.writeFileSync(`${S}/${f}`, Buffer.from(r.result.data, "base64")); };
  const go = async (url) => { await cmd("Page.navigate", { url }); };
  const close = () => fetch(`http://127.0.0.1:${process.env.E2E_CDP}/json/close/${t.id}`);
  return { cmd, ev, J, logs, shot, go, close };
}
export async function ticket(key, kind = "login") {
  const r = await fetch(`${B}/api/ticket`, { method: "POST", headers: { "X-Token": key, "Content-Type": "application/json" }, body: JSON.stringify({ kind }) });
  return (await r.json()).ticket;
}
let fails = 0;
export function check(name, ok, extra = "") { console.log(`${ok ? "ok  " : "FAIL"} ${name}${extra ? "  " + extra : ""}`); if (!ok) fails++; }
export const failed = () => fails;
export const key = () => fs.readFileSync(`${S}/key`, "utf8").trim();
export async function http(path, { method = "GET", token, body } = {}) {
  const r = await fetch(`${B}${path}`, { method, headers: { ...(token ? { "X-Token": token } : {}), ...(body ? { "Content-Type": "application/json" } : {}) },
    body: body ? JSON.stringify(body) : undefined });
  const text = await r.text();
  let json = null; try { json = JSON.parse(text); } catch {}
  return { status: r.status, json, text };
}
export const ntfy = () => fs.existsSync(`${S}/ntfy.out`) ? fs.readFileSync(`${S}/ntfy.out`, "utf8").trim().split("\n").filter(Boolean).map((l) => JSON.parse(l)) : [];
export const done = () => { console.log(failed() ? `${failed()} FAILED` : "all passed"); process.exit(failed() ? 1 : 0); };
