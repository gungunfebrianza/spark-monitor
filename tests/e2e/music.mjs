import fs from "node:fs";
import { execFileSync } from "node:child_process";
import { tab, ticket, check, sleep, B, http, done } from "./lib.mjs";

const token = process.env.E2E_TOKEN;
const dir = process.env.HOME + "/Downloads/";
fs.mkdirSync(dir, { recursive: true });
const ffmpeg = args => execFileSync("ffmpeg", ["-loglevel", "error", "-y", "-f", "lavfi", "-i", "sine=duration=12", ...args]);
ffmpeg(["-f", "lavfi", "-i", "color=green:s=120x120:r=1:d=1", "-map", "0:a", "-map", "1:v",
  "-c:v", "mjpeg", "-disposition:v", "attached_pic", "-metadata", "title=Demo",
  "-metadata", "artist=Test artist", dir + "one.mp3"]);
ffmpeg([dir + "two.wav"]);
const issue = async name => (await http("/api/ticket", { method: "POST", token, body: { kind: "music", name } })).json.ticket;
const url = B + "/api/files/music?ticket=" + await issue("one.mp3");
check("music requires a ticket", (await fetch(B + "/api/files/music?name=one.mp3")).status === 401);
check("metadata requires auth", (await fetch(B + "/api/files/music-info?name=one.mp3")).status === 401);
const original = fs.readFileSync(dir + "one.mp3");
for (const start of [0, 2500]) {
  const r = await fetch(url + "&name=two.wav", { headers: { Range: "bytes=" + start + "-" + (start + 99) } });
  check("seek scoped to original track " + start, r.status === 206 && original.subarray(start, start + 100).equals(Buffer.from(await r.arrayBuffer())));
}
fs.symlinkSync(dir + "one.mp3", dir + "link.mp3");
check("no symlink playback", (await fetch(B + "/api/files/music?ticket=" + await issue("link.mp3"))).status === 404);
const converted = await fetch(B + "/api/files/music-info?kind=fallback&name=two.wav", { headers: { "X-Token": token } });
check("MP3 fallback", converted.ok && converted.headers.get("content-type") === "audio/mpeg" && (await converted.arrayBuffer()).byteLength > 1000);
const T = await tab();
await T.go(B + "/#ticket=" + await ticket(token));
async function expect(name, expr) {
  for (let i = 0; i < 50; i++) {
    if (await T.ev(expr) === true) return check(name, true);
    await sleep(100);
  }
  check(name, false, await T.ev('document.querySelector("#music")?.innerText'));
}
await expect("connected", "ws?.readyState === 1");
await T.ev('openPanel("files")');
await expect("play controls", '!!document.querySelector(\'[title="Play one.mp3"]\')');
await T.ev(`document.querySelector('[title="Play one.mp3"]').click();
  document.querySelector('[title="Queue two.wav"]').click()`);
await expect("playing with tags and artwork", `$("music").querySelector("strong").textContent === "Demo" &&
  $("music").textContent.includes("Test artist") && !!$("music").querySelector(".cover").style.backgroundImage &&
  Number($("music").querySelector(".seek").value) > 0`);
await T.ev(`$("music").querySelector(".play").click(); $("music").querySelector(".list").click()`);
await expect("pause and queue", 'document.querySelector("#music .play").title === "Play" && document.querySelectorAll("#music .queue .row").length === 2');
await T.ev('document.querySelector("#music .next").click()');
await expect("next track", 'document.querySelector("#music strong").textContent === "two" && Number(document.querySelector("#music .seek").value)>0');
await T.ev(`const slider = document.querySelector("#music .seek"); slider.value = 8; slider.dispatchEvent(new Event("input"))`);
await expect("seek", 'document.querySelector("#music .time span").textContent === "0:08"');
await T.ev('document.querySelector("#music .prev").click()');
await expect("previous track", 'document.querySelector("#music strong").textContent === "Demo" && Number(slider.max)>10');
await T.ev('slider.value = 11.8; slider.dispatchEvent(new Event("input"))');
await expect("advance automatically", 'document.querySelector("#music strong").textContent === "two" && Number(slider.value)>0');
await T.ev(`document.querySelector('[title="Move up"]:not(:disabled)').click()`);
await expect("reorder keeps current track", 'document.querySelector("#music .queue .row").classList.contains("active")');
await T.ev('document.querySelector("#music .pop").click()');
await expect("pop-out", '!document.getElementById("music")');
await T.ev("music.stop()");
await expect("return and clear", 'document.getElementById("music")?.hidden === true');
check("no page errors", T.logs.length === 0, T.logs.join(" | "));
await T.close();
done();
