// Checks the YouTube quality list read inside the page (extension/src/youtube_main.js
// answering content.js), in headless Edge. The test page is served as www.youtube.com
// (a local HTTPS server with a throwaway certificate; only this test's browser maps the
// name to it and accepts the certificate) with a stand-in YouTube
// player and a stand-in extension API that records what is sent to the background.
//
//  - the click lists the player's qualities at once, without asking the background
//    (no "overlayQualities" message: nothing waits for the service worker or SDM);
//  - SDM is asked to read the video meanwhile ("overlayWarm"), once;
//  - a player still loading (no data yet) is asked again until it has some.
//
// Usage: node tests/youtube_page_check.mjs   (exit code 0 = pass)
import { readFileSync, mkdtempSync, rmSync, existsSync } from "node:fs";
import { execFile, execFileSync } from "node:child_process";
import { createServer } from "node:https";
import { tmpdir } from "node:os";
import { join, dirname } from "node:path";
import { fileURLToPath } from "node:url";

const root = join(dirname(fileURLToPath(import.meta.url)), "..");
const src = (f) => readFileSync(join(root, "extension/src", f), "utf8").replace(/<\/script/gi, "<\\/script");
const ID = "aqz-KE-bpKQ";
const response = {
  videoDetails: { videoId: ID, title: "Big Buck Bunny", lengthSeconds: "635", isLive: false },
  streamingData: {
    adaptiveFormats: [
      { itag: 137, mimeType: 'video/mp4; codecs="avc1.640028"', bitrate: 4000000, width: 1920, height: 1080, fps: 60, contentLength: "300000000", qualityLabel: "1080p60" },
      { itag: 136, mimeType: 'video/mp4; codecs="avc1.4d401f"', bitrate: 2000000, width: 1280, height: 720, fps: 30, contentLength: "150000000", qualityLabel: "720p" },
      { itag: 140, mimeType: 'audio/mp4; codecs="mp4a.40.2"', bitrate: 130000, contentLength: "10000000", audioTrack: { audioIsDefault: true } },
    ],
  },
};

const page = `<!doctype html><html><head><meta charset="utf-8"><title>Big Buck Bunny - YouTube</title>
<style>body{margin:0} #movie_player{position:absolute;left:20px;top:20px;width:640px;height:360px;background:#000}</style>
<script>
const attach = Element.prototype.attachShadow;
Element.prototype.attachShadow = function (o) { return attach.call(this, { ...o, mode: "open" }); };
window.requestAnimationFrame = (f) => setTimeout(() => f(performance.now()), 16);
const sent = [];
globalThis.chrome = {
  runtime: { sendMessage: async (m) => { sent.push(m); return m.type === "overlayStreams" ? { ok: true, streams: [] } : { ok: true }; } },
  storage: { local: { get: async (d) => ({ ...d }), set: async () => {} }, onChanged: { addListener() {} } },
};
// The page's player: no data for its first two questions (still loading), then all of it.
let asked = 0;
window.__player = { getPlayerResponse: () => (++asked <= 2 ? null : ${JSON.stringify(response)}) };
</script>
<script>${src("youtube.js")}</script>
<script>${src("youtube_main.js")}</script>
<script>${src("youtube.js")}</script>
<script>${src("content.js")}</script>
</head><body>
<div id="movie_player" class="html5-video-player"><video src="blob:x" width="640" height="360"></video></div>
<pre id="out" style="position:absolute;top:600px"></pre>
<script>
document.getElementById("movie_player").getPlayerResponse = () => window.__player.getPlayerResponse();
const wait = (ms) => new Promise((r) => setTimeout(r, ms));
const sr = () => document.querySelector("sdm-video-overlay")?.shadowRoot;
const titles = () => [...sr().querySelectorAll(".menu:not([hidden]) .item")].map((i) => i.querySelector("b")?.textContent || i.textContent);
window.onload = async () => {
  const out = {};
  try {
    await wait(100);
    const r = document.querySelector("video").getBoundingClientRect();
    document.dispatchEvent(new MouseEvent("mousemove", { clientX: r.left + 200, clientY: r.top + 150, bubbles: true }));
    await wait(150);
    out.shown = !!sr() && sr().querySelector(".wrap").style.display === "flex";
    const t = performance.now();
    sr().querySelector(".btn").click();
    for (let i = 0; i < 60 && !titles().includes("1080p"); i++) await wait(25);
    out.ms = Math.round(performance.now() - t);
    out.items = titles();
    out.head = sr().querySelector(".menu .head")?.textContent;
    out.from = sr().querySelector(".group")?.dataset.from;
    out.asked = asked;
    await wait(300);
    out.types = sent.map((m) => m.type);
    out.warm = sent.filter((m) => m.type === "overlayWarm").map((m) => m.url);
  } catch (e) {
    out.error = String(e) + " " + e.stack;
  }
  document.getElementById("out").textContent = "RESULT" + JSON.stringify(out) + "END";
};
</script></body></html>`;

const edge = ["C:/Program Files (x86)/Microsoft/Edge/Application/msedge.exe", "C:/Program Files/Microsoft/Edge/Application/msedge.exe"].find(existsSync);
if (!edge) {
  console.log("SKIP: Edge not found");
  process.exit(0);
}
const dir = mkdtempSync(join(tmpdir(), "sdm-ytpage-"));
// youtube.com only loads over HTTPS (HSTS): a certificate for this run only.
try {
  execFileSync("openssl", ["req", "-x509", "-newkey", "rsa:2048", "-nodes", "-days", "1", "-subj", "/CN=www.youtube.com", "-keyout", join(dir, "key.pem"), "-out", join(dir, "cert.pem")], { stdio: "ignore" });
} catch {
  console.log("SKIP: openssl not found");
  rmSync(dir, { recursive: true, force: true });
  process.exit(0);
}
const server = createServer({ key: readFileSync(join(dir, "key.pem")), cert: readFileSync(join(dir, "cert.pem")) }, (req, res) => {
  res.writeHead(200, { "content-type": "text/html; charset=utf-8" });
  res.end(page);
});
await new Promise((r) => server.listen(0, "127.0.0.1", r));
const port = server.address().port;
let dom = "";
try {
  dom = await new Promise((resolve, reject) =>
    execFile(edge, ["--headless=new", "--disable-gpu", "--window-size=1000,800", `--user-data-dir=${join(dir, "profile")}`, `--host-resolver-rules=MAP www.youtube.com 127.0.0.1`, "--ignore-certificate-errors",
      "--virtual-time-budget=10000", "--dump-dom", `https://www.youtube.com:${port}/watch?v=${ID}`], { encoding: "utf8", timeout: 240000 }, (e, out) => (e ? reject(e) : resolve(out))));
} finally {
  server.close();
  try { rmSync(dir, { recursive: true, force: true }); } catch { /* Edge may still hold the profile */ }
}
const m = dom.match(/<pre id="out"[^>]*>RESULT(.*?)END<\/pre>/s);
if (!m) {
  console.error("no result in the page:\n" + dom.slice(-1500));
  process.exit(1);
}
const r = JSON.parse(m[1].replace(/&amp;/g, "&").replace(/&lt;/g, "<").replace(/&gt;/g, ">").replace(/&quot;/g, '"'));
const checks = [
  ["no error", !r.error],
  ["the button shows on the player", r.shown === true],
  ["the qualities come from the page", r.from === "page" && ["1080p", "720p", "Audio only"].every((t) => r.items?.includes(t))],
  ["under the video's title", r.head === "Big Buck Bunny"],
  ["a loading player is asked again", r.asked >= 3],
  ["the background is not asked for the list", !r.types?.includes("overlayQualities")],
  ["SDM is asked to read the video meanwhile, once", r.warm?.length === 1 && r.warm[0].includes(ID)],
];
let failed = 0;
for (const [name, ok] of checks) {
  console.log(`${ok ? "ok  " : "FAIL"} ${name}`);
  if (!ok) failed++;
}
console.log(`listed ${r.ms} ms after the click (the player had no data for its first two questions)`);
if (failed) {
  console.log(JSON.stringify(r, null, 1));
  process.exit(1);
}
console.log(`youtube page: ${checks.length} checks passed`);
