// The picture itself: what the page draws (in its worker, or on the page) matches the screen.
import { tab, ticket, check, sleep, B, done } from "./lib.mjs";
// The master token makes tickets too, so this suite runs on its own.
const KEY = process.env.E2E_TOKEN;

// Compare what the page shows with a lossless screenshot: share of identical pixels, mean error.
const COMPARE = `(async () => {
  const r = await api("/api/screenshot");
  const shot = await createImageBitmap(await r.blob());
  const w = shot.width, h = shot.height;
  const read = (img) => { const c = new OffscreenCanvas(w, h), g = c.getContext("2d"); g.drawImage(img, 0, 0); return g.getImageData(0, 0, w, h).data; };
  const want = read(shot), got = read(await paint.peek(0, 0, Math.max(w, h)));
  let same = 0, err = 0;
  for (let i = 0; i < want.length; i += 4) {
    const d = Math.abs(want[i] - got[i]) + Math.abs(want[i + 1] - got[i + 1]) + Math.abs(want[i + 2] - got[i + 2]);
    if (d === 0) same++;
    err += d / 3;
  }
  const n = want.length / 4;
  return [paint.inWorker, Math.round(same / n * 1000) / 10, Math.round(err / n * 100) / 100];
})()`;

for (const [name, query, worker] of [["worker", "", true], ["page", "?draw=page", false]]) {
  const T = await tab();
  // Start from clean settings for this site (an earlier suite may have left video mode on).
  await T.go(`${B}/sw.js`); await sleep(200); await T.ev("localStorage.clear()");
  await T.go(`${B}/${query}#ticket=${await ticket(KEY)}`); await sleep(3500);
  // Let lossy areas settle (they are re-sent sharp after 300 ms).
  await sleep(1000);
  const res = await T.ev(COMPARE);
  if (!Array.isArray(res)) console.log("compare failed:", res);
  const [inWorker, same, err] = Array.isArray(res) ? res : [null, 0, 99];
  check(`${name}: drawn ${worker ? "in a worker" : "on the page"}`, inWorker === worker);
  // Flat areas arrive lossless (PNG), the rest as sharp JPEG: nearly all pixels exact, tiny error.
  check(`${name}: picture matches the screen`, same > 90 && err < 1.5, `${same}% exact, mean error ${err}`);
  // Video mode (H.264 through WebCodecs): frames reach the painter too.
  await T.ev(`$("mode").value = "video"; $("mode").dispatchEvent(new Event("change"))`); await sleep(3000);
  const v = await T.ev(COMPARE);
  check(`${name}: video mode draws`, Array.isArray(v) && v[2] < 8 && await T.J("!!video.dec"), JSON.stringify(v));
  check(`${name}: no page errors`, T.logs.length === 0, T.logs.join(" | "));
  await T.ev(`$("mode").value = "auto"; $("mode").dispatchEvent(new Event("change"))`); await sleep(300);
  await T.close();
}
done();
