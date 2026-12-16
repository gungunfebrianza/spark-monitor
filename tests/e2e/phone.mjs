import { tab, ticket, check, failed, sleep, B, key } from "./lib.mjs";
import fs from "fs";
const KEY = key();
const P = await tab({ mobile: true, w: 412, h: 860 });
await P.go(`${B}/phone/#ticket=${await ticket(KEY)}`); await sleep(9000);
const st = await P.J(`[ws && ws.readyState, W, H, $("b-apps").hidden, $("b-monitor").hidden, document.title]`);
check("phone screen connects at 1080x1920", st[0] === 1 && st[1] === 1080 && st[2] === 1920 && st[3] === false && st[4] === true, JSON.stringify(st));
await P.ev(`$("b-apps").click()`); await sleep(1500);
const names = await P.J(`[...document.querySelectorAll("#ap-list button")].map(b => b.textContent)`);
check("app list", names.length > 5 && names.includes("Terminal"), `${names.length}: ${names.slice(0, 12).join(", ")}`);
await P.shot("p-apps.png");
await P.ev(`[...document.querySelectorAll("#ap-list button")].find(b => b.textContent === "Terminal").click()`);
await sleep(6000);
await P.ev(`$("b-apps").click()`); await sleep(1500);
const wins = await P.J(`[...document.querySelectorAll("#ap-wins .item")].map(i => i.textContent)`);
check("terminal window opened on the phone screen", wins.length >= 1, JSON.stringify(wins));
await P.ev(`closeMenus()`); await sleep(1000);
await P.shot("p-term.png");
// typing reaches the phone screen's terminal
await P.ev(`send({t:"txt", s:"echo phone-screen-ok"})`); await P.ev(`send({t:"k",c:28,d:true}); send({t:"k",c:28,d:false})`); await sleep(1500);
await P.shot("p-term2.png");
const r = await (await fetch(`${B}/api/phone-screen`, { headers: { "X-Token": KEY } })).json();
check("phone screen running", r.running === true);
// main screen unaffected
console.log("logs:", P.logs.join("\n"));
await P.close();
console.log(failed() ? `${failed()} FAILED` : "all passed");
