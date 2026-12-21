import fs from "node:fs";
import { tab, ticket, check, sleep, B, S, done } from "./lib.mjs";

const T = await tab();
await T.go(`${B}/#ticket=${await ticket(process.env.E2E_TOKEN)}`);
async function expect(name, expr) {
  for (let i = 0; i < 60; i++) {
    if (await T.ev(expr) === true) return check(name, true);
    await sleep(100);
  }
  check(name, false, await T.ev('$("sound-status").textContent'));
}
await expect("connected", "ws?.readyState === 1");
await T.ev(`$("b-audio").click(); $("audio-only").click()`);
await expect("audio only streams Opus", 'audio.started && audio.codec === "opus" && view_.sentPause');
check("virtual sink created", fs.existsSync(S + "/virtual"));
await T.ev(`$("volume").value = 37; $("volume").dispatchEvent(new Event("input"));
  $("sound-quality").value = "192"; $("sound-quality").dispatchEvent(new Event("change"))`);
await expect("local gain and music profile", 'audio.gain.gain.value.toFixed(2) === "0.37" && audio.started && audio.format.includes("192 kbps")');
await T.ev('$("sound-close").click(); $("return-screen").click()');
await expect("desktop restored", '!view_.sentPause && audio.on');
const other = await tab();
await expect("hidden tab keeps audio", 'document.hidden && view_.sentPause && audio.active() && audio.actx.state === "running"');
await other.close();
await expect("foreground", '!document.hidden');
await T.ev(`$("sound-quality").value = "pcm"; $("sound-quality").dispatchEvent(new Event("change"))`);
await expect("PCM playback", 'audio.codec === "pcm" && audio.started');
await expect("capture exit detected", 'audio.failures > 0');
await expect("automatic retry", 'audio.codec === "pcm" && audio.started && !audio.failures');
check("Auto responds to repeated underruns", await T.ev(`(() => {
  const saved = settings.soundQuality; settings.soundQuality = "auto";
  audio.underrun(); audio.underrun();
  const reduced = audio.bitrate() === 48 && audio.slowUntil > performance.now();
  settings.soundQuality = saved;
  return reduced;
})()`) === true);
await T.ev('audio.toggle()');
await expect("stopped", '!audio.on && audio.actx.state === "suspended"');
const pid = fs.readFileSync(S + "/tone.pid", "utf8").trim();
await sleep(500);
check("encoder stopped", !fs.existsSync("/proc/" + pid));
check("no page errors", T.logs.length === 0, T.logs.join(" | "));
await T.close();
done();
