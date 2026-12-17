// Desktop Doctor: GNOME's crash screen is noticed, the phone and the page get a Restart button,
// and pressing it restarts the login screen (a stand-in systemctl records it).
import fs from "fs";
import { tab, ticket, check, sleep, B, S, http, ntfy, done } from "./lib.mjs";
const KEY = process.env.E2E_TOKEN;
const DIR = `${S}/doctor`;            // SPARK_MONITOR_TEST_DOCTOR (run.sh)
const calls = () => fs.existsSync(`${S}/calls.log`) ? fs.readFileSync(`${S}/calls.log`, "utf8") : "";
const restarts = () => calls().split("\n").filter((l) => l.includes("restart gdm.service")).length;

let r = await http("/api/settings", { token: KEY });
check("doctor: on by default, setup needed", r.json?.settings?.doctor === true && r.json?.doctor?.helper === false && r.json?.doctor?.crashed === false, JSON.stringify(r.json?.doctor));
r = await http("/api/doctor/restart", { method: "POST", token: KEY });
check("doctor: restart explains the setup", r.status === 409 && r.text.includes("doctor.sh on"), r.text);

const T = await tab();
await T.go("about:blank"); await sleep(200);
await T.go(`${B}/#ticket=${await ticket(KEY)}`); await sleep(3000);

fs.writeFileSync(`${DIR}/helper`, ""); fs.writeFileSync(`${DIR}/crashed`, "");
await sleep(6500);
const alert = ntfy().find((n) => n.title === "The Spark's desktop crashed");
check("doctor: crash alert with a Restart button", !!alert && alert.actions.some((a) => a.label === "Restart desktop") && alert.message.includes("by itself"), JSON.stringify(alert?.actions?.map((a) => a.label)));
check("doctor: page shows the crash", await T.J(`[!$("banner").hidden, $("banner-msg").textContent.includes("crashed"), $("banner-btn").textContent]`).then((v) => v[0] && v[1] && v[2] === "Restart desktop"));

const before = restarts();
await T.ev(`$("banner-btn").click()`); await sleep(1500);
check("doctor: page button restarts the login screen", restarts() === before + 1, calls().split("\n").slice(-3).join(" | "));
check("doctor: page says it's restarting", await T.J(`$("banner-msg").textContent`).then((t) => t.includes("Restarting the desktop")));

const btn = alert?.actions.find((a) => a.label === "Restart desktop");
check("doctor: alert button restarts it too", btn && (await fetch(btn.url, { method: "POST" })).ok && (await sleep(1500), restarts() === before + 2));

fs.rmSync(`${DIR}/crashed`);
await T.ev(`doctor.on({ crashed: true })`);   // banner up again, then the server says it's fixed
await sleep(6500);
check("doctor: banner goes when it's fixed", await T.J(`$("banner").hidden || !$("banner-msg").textContent.includes("crashed")`));
check("doctor: no page errors", T.logs.length === 0, T.logs.join(" | "));
await T.close();
done();
