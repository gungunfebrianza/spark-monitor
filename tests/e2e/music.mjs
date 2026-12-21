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
await T.ev('$("library").open = true; $("library-search").value = "test artist"; $("library-search").dispatchEvent(new Event("input"))');
await expect("library artist search", '$("library-rows").children.length === 1 && $("library-rows").textContent.includes("Demo")');
await T.ev(`$("library-search").value = ""; window.prompt = () => "Travel"; document.querySelector("#music .save-list").click()`);
await expect("saved two tracks", 'JSON.parse(localStorage.getItem("sm-music-lists"))[0].tracks.length === 2');
await T.ev('music.stop(); $("library-play").click()');
await expect("play saved queue", 'document.querySelectorAll("#music .queue .row").length === 2 && Number(slider.value)>0');
await T.ev('document.querySelector("#music .eq").click(); document.querySelector("#music .bass").click()');
await expect("equalizer and spectrum", 'settings.eq[0] === 5 && document.querySelector("#music canvas").getContext("2d").getImageData(0,0,300,54).data.some(x=>x>0)');
const U = await tab();
await U.go(B + "/#ticket=" + await ticket(token));
await expect("destination connected", 'document.querySelector("#music .target").options.length >= 2');
const dest = await U.ev("ctlInfo.you");
await T.ev(`slider.value = 5; slider.dispatchEvent(new Event("input")); document.querySelector("#music .target").value = ${dest}; document.querySelector("#music .transfer").click()`);
await sleep(500);
check("handoff waits for acceptance", await U.ev('!$("music-offer").hidden') === true && await T.ev('document.querySelector("#music .play").title === "Pause"') === true);
await U.ev('$("music-accept").click()');
await expect("sender pauses after acceptance", 'document.querySelector("#music .play").title === "Play"');
check("receiver resumes queue and position", await U.ev('document.querySelectorAll("#music .queue .row").length === 2 && Number(document.querySelector("#music .seek").value) >= 4.9') === true);
check("receiver page errors", U.logs.length === 0, U.logs.join(" | "));
await U.close();
await T.cmd("Page.bringToFront");
await T.ev('document.querySelector("#music .pop").click()');
await expect("pop-out", '!document.getElementById("music")');
await T.ev("music.stop()");
await expect("return and clear", 'document.getElementById("music")?.hidden === true');
check("no page errors", T.logs.length === 0, T.logs.join(" | "));
await T.close();
done();
