// Checks the extension's in-page download buttons (extension/src/content.js) in headless
// Edge: the real content script runs in a test page with a stand-in extension API (it
// records what would be sent to SDM), and the page hovers and clicks like a user would.
//
//  - the button is one fixed size on every element and with every label;
//  - a large image lists its sizes, largest first (srcset, <picture> sources, an image
//    CDN URL with commas);
//  - a small picture (an icon) gets none;
//  - an image that links to its full-size file offers that first;
//  - a video lists the qualities SDM finds for the page it links to (with the video's
//    title), plus the file and the streams seen on the tab; a quality is sent with it;
//  - resting the pointer on a video starts finding its qualities, so the click shows
//    them at once, and a list found once is not asked for again;
//  - a player whose video is covered (YouTube before playing: a thumbnail over it) gets
//    the button, on the player; an article with one small video in it does not;
//  - an audio player gets the button above its controls;
//  - "Button position" puts it in another corner; the keyboard shortcut opens the menu
//    for the largest video; arrow keys move through the menu;
//  - "Hide these buttons on <site>" turns them off for the site.
//
// Usage: node tests/overlay_check.mjs   (exit code 0 = pass)
import { readFileSync, writeFileSync, mkdtempSync, rmSync } from "node:fs";
import { execFileSync } from "node:child_process";
import { tmpdir } from "node:os";
import { join, dirname } from "node:path";
import { fileURLToPath, pathToFileURL } from "node:url";

const root = join(dirname(fileURLToPath(import.meta.url)), "..");
const content = readFileSync(join(root, "extension/src/content.js"), "utf8");
const svg = (w, h) => `data:image/svg+xml,${encodeURIComponent(`<svg xmlns="http://www.w3.org/2000/svg" width="${w}" height="${h}"><rect width="100%" height="100%" fill="#89a"/></svg>`)}`;

const page = `<!doctype html><html><head><meta charset="utf-8"><title>Overlay test</title>
<style>body{margin:0} .p{position:absolute;display:block} img,video,audio{display:block}</style>
<script>
// The overlay's shadow root is closed; open it so the test can look inside.
const attach = Element.prototype.attachShadow;
Element.prototype.attachShadow = function (o) { return attach.call(this, { ...o, mode: "open" }); };
// Headless Edge with a virtual time budget draws no frames, so animation frames never come.
window.requestAnimationFrame = (f) => setTimeout(() => f(performance.now()), 16);
const sent = [];
const store = { overlay: true, overlayImages: true, overlayOffSites: [] };
const listeners = [];
const onMessage = [];
globalThis.chrome = {
  runtime: {
    onMessage: { addListener: (f) => onMessage.push(f) },
    sendMessage: async (m) => {
      sent.push(m);
      if (m.type === "overlayStreams") return { ok: true, streams: [{ url: "https://cdn.example/live/master.m3u8", kind: "hls" }] };
      if (m.type === "overlayQualities") {
        await new Promise((r) => setTimeout(r, 150));
        return { ok: true, title: "Clip title", choices: [{ key: "h1080", label: "1080p", detail: "mp4 · avc1 · ~245.0 MB" }, { key: "h720", label: "720p", detail: "mp4" }, { key: "audio", label: "Audio only", detail: "m4a" }] };
      }
      return { ok: true };
    },
  },
  storage: {
    local: {
      get: async (d) => ({ ...d, ...store }),
      set: async (v) => {
        Object.assign(store, v);
        const ch = Object.fromEntries(Object.keys(v).map((k) => [k, { newValue: v[k] }]));
        listeners.forEach((f) => f(ch));
      },
    },
    onChanged: { addListener: (f) => listeners.push(f) },
  },
};
</script>
<script>${content.replace(/<\/script/gi, "<\\/script")}</script>
</head><body>
<picture class="p" style="left:20px;top:20px">
  <source media="(max-width: 1px)" srcset="https://img.example/upload/w_800,c_fill/a.jpg 800w, https://img.example/upload/w_1600,c_fill/a.jpg 1600w">
  <img id="big" src="${svg(400, 300)}" width="400" height="300" alt="big">
</picture>
<img id="icon" class="p" style="left:460px;top:20px" src="${svg(32, 32)}" width="200" height="200" alt="icon">
<a class="p" style="left:20px;top:360px" href="https://img.example/full/b.png"><picture>
  <source media="(max-width: 1px)" srcset="https://img.example/thumb/b-640.jpg 640w">
  <img id="linked" src="${svg(300, 300)}" width="240" height="180" alt="linked">
</picture></a>
<a class="p" style="left:460px;top:360px" href="https://site.example/watch?v=1"><video id="vid" src="https://media.example/clip.mp4" width="400" height="225"></video></a>
<video id="vid2" class="p" style="left:460px;top:640px" src="https://media.example/other.mp4" width="400" height="225"></video>
<audio id="aud" class="p" style="left:20px;top:680px;width:320px" controls src="https://media.example/song.mp3"></audio>
<div id="player" class="p" style="left:880px;top:300px;width:300px;height:200px;overflow:hidden">
  <video src="https://media.example/covered.mp4" style="position:absolute;left:0;top:-400px;width:300px;height:200px"></video>
  <div style="position:absolute;inset:0;background:#333"></div>
</div>
<div id="article" class="p" style="left:880px;top:540px;width:300px;height:340px">
  <video src="https://media.example/small.mp4" width="240" height="135"></video>
  <p id="atext" style="margin:0;height:180px">Some text under a small video.</p>
</div>
<pre id="out" style="position:absolute;top:900px"></pre>
<script>
const wait = (ms) => new Promise((r) => setTimeout(r, ms));
const sr = () => document.querySelector("sdm-video-overlay")?.shadowRoot;
const shown = () => sr()?.querySelector(".wrap")?.style.display === "flex";
const btn = () => sr().querySelector(".btn");
const items = () => [...sr().querySelectorAll(".menu:not([hidden]) .item")];
const lastDownload = () => sent.filter((m) => m.type === "overlayDownload").pop() || null;
async function hover(id) {
  const r = document.getElementById(id).getBoundingClientRect();
  document.dispatchEvent(new MouseEvent("mousemove", { clientX: r.left + r.width / 2, clientY: r.top + r.height / 2, bubbles: true }));
  await wait(120);
}
const width = () => Math.round(btn().getBoundingClientRect().width);
const heads = () => [...sr().querySelectorAll(".menu:not([hidden]) .head")].map((h) => h.textContent);
const titles = () => items().map((i) => i.querySelector("b")?.textContent || i.textContent);
window.onload = async () => {
  const out = { widths: [] };
  try {
    await wait(100);
    await hover("icon");
    out.iconShown = shown();

    await hover("big");
    out.bigShown = shown();
    out.widths.push(width());
    btn().click();
    await wait(120);
    out.bigItems = titles();
    out.bigSentEarly = lastDownload();
    items()[0]?.click();
    await wait(30);
    out.widths.push(width());
    await wait(120);
    out.bigSent = lastDownload();
    out.bigLabel = btn().textContent;
    out.widths.push(width());

    await hover("linked");
    out.widths.push(width());
    btn().click();
    await wait(120);
    out.linkedItems = titles();
    items()[0]?.click();
    await wait(120);
    out.linkedSent = lastDownload();

    await hover("vid");
    out.vidShown = shown();
    out.widths.push(width());
    btn().click();
    await wait(60);
    out.vidLoading = titles();
    await wait(400);
    out.vidHeads = heads();
    out.vidItems = titles();
    items().find((i) => i.querySelector("b")?.textContent === "1080p")?.click();
    await wait(120);
    out.vidSent = lastDownload();

    const asked = () => sent.filter((m) => m.type === "overlayQualities" && /master\.m3u8/.test(m.url));
    await hover("vid2");
    await wait(700);
    out.earlyAsked = asked().map((m) => !!m.prefetch);
    btn().click();
    await wait(40);
    out.vid2Items = titles();
    out.vid2Asked = asked().length;
    document.body.click();

    await hover("player");
    out.playerShown = shown();
    const pr = document.getElementById("player").getBoundingClientRect();
    const br = btn().getBoundingClientRect();
    out.onPlayer = br.top >= pr.top && br.bottom <= pr.bottom && br.right <= pr.right && br.left >= pr.left;
    await wait(1600);
    await hover("atext");
    await wait(1600);
    out.articleShown = shown();

    await hover("aud");
    out.audShown = shown();
    out.widths.push(width());
    out.audAbove = btn().getBoundingClientRect().bottom <= document.getElementById("aud").getBoundingClientRect().top;

    // Bottom left: the button sits in the element's bottom-left corner.
    await chrome.storage.local.set({ overlayPos: "bl" });
    await wait(50);
    await hover("vid");
    {
      const v = document.getElementById("vid").getBoundingClientRect();
      const b = btn().getBoundingClientRect();
      out.cornerBL = Math.abs(b.left - (v.left + 10)) <= 2 && Math.abs(b.bottom - (v.bottom - 10)) <= 2;
    }
    await chrome.storage.local.set({ overlayPos: "tr" });
    await wait(50);
    document.body.click();
    await wait(1600);

    // The keyboard shortcut (the background sends "openMediaMenu"): the largest video's menu.
    const answer = await new Promise((r) => onMessage.forEach((f) => f({ type: "mediaCandidate" }, {}, r)));
    out.candidate = answer;
    onMessage.forEach((f) => f({ type: "openMediaMenu" }, {}, () => {}));
    await wait(700);
    out.shortcutItems = titles();
    // Arrow keys move through the menu.
    const its = items();
    its[0].focus();
    sr().querySelector(".menu").dispatchEvent(new KeyboardEvent("keydown", { key: "ArrowDown", bubbles: true }));
    out.arrowMoved = sr().activeElement === its[1];
    document.body.click();
    await wait(100);

    await hover("vid");
    btn().click();
    await wait(200);
    items().find((i) => /Hide these buttons/.test(i.textContent))?.click();
    await wait(120);
    out.offSites = store.overlayOffSites;
    out.hiddenNow = !shown();
    await hover("big");
    out.bigAfterOff = shown();
  } catch (e) {
    out.error = String(e) + " " + e.stack;
  }
  document.getElementById("out").textContent = "RESULT" + JSON.stringify(out) + "END";
};
</script></body></html>`;

const dir = mkdtempSync(join(tmpdir(), "sdm-overlay-"));
const file = join(dir, "page.html");
writeFileSync(file, page);
const edge = ["C:/Program Files (x86)/Microsoft/Edge/Application/msedge.exe", "C:/Program Files/Microsoft/Edge/Application/msedge.exe"].find((p) => {
  try { readFileSync(p, { flag: "r" }).length; return true; } catch { return false; }
});
if (!edge) {
  console.log("SKIP: Edge not found");
  process.exit(0);
}
let dom;
try {
  dom = execFileSync(edge, ["--headless=new", "--disable-gpu", "--window-size=1200,1000", `--user-data-dir=${join(dir, "profile")}`, "--virtual-time-budget=15000", "--dump-dom", pathToFileURL(file).href], { encoding: "utf8", timeout: 240000 });
} finally {
  try { rmSync(dir, { recursive: true, force: true }); } catch { /* Edge may still hold the profile */ }
}
const m = dom.match(/<pre id="out"[^>]*>RESULT(.*?)END<\/pre>/s);
if (!m) {
  console.error("no result in the page:\n" + dom.slice(-2000));
  process.exit(1);
}
const r = JSON.parse(m[1].replace(/&amp;/g, "&").replace(/&lt;/g, "<").replace(/&gt;/g, ">").replace(/&quot;/g, '"'));
const checks = [
  ["no error", !r.error],
  ["an icon gets no button", r.iconShown === false],
  ["a large image gets the button", r.bigShown === true],
  ["the button never changes size", r.widths?.length === 6 && r.widths.every((w) => w === r.widths[0] && w > 100)],
  ["an image opens its sizes, largest first", r.bigItems?.[0] === "1600 px wide" && r.bigItems?.[1] === "800 px wide" && !r.bigSentEarly],
  ["the picked size is downloaded", r.bigSent?.url === "https://img.example/upload/w_1600,c_fill/a.jpg" && r.bigSent?.kind == null],
  ["the button says it was sent", r.bigLabel === "Sent to SDM"],
  ["a linked image offers the full size first", r.linkedItems?.[0] === "Full size" && r.linkedItems?.[1] === "640 px wide"],
  ["the full size is downloaded", r.linkedSent?.url === "https://img.example/full/b.png"],
  ["a video gets the button", r.vidShown === true],
  ["best quality can be picked while the list loads", r.vidLoading?.includes("Best quality")],
  ["the video lists its qualities under its title", r.vidHeads?.includes("Clip title") && ["1080p", "720p", "Audio only"].every((t) => r.vidItems?.includes(t))],
  ["the video's other sources are listed too", ["Download this video", "Stream (HLS)"].every((t) => r.vidItems?.includes(t)) && !r.vidItems?.some((t) => /yt-dlp/.test(t))],
  ["the picked quality goes to SDM", r.vidSent?.kind === "media" && r.vidSent?.url === "https://site.example/watch?v=1" && r.vidSent?.quality === "h1080"],
  ["resting on a video finds its qualities early", r.earlyAsked?.length === 1 && r.earlyAsked[0] === true],
  ["the click shows them at once, without asking again", r.vid2Items?.includes("1080p") && !r.vid2Items?.includes("Best quality") && r.vid2Asked === 1],
  ["a covered player's video gets the button, on the player", r.playerShown === true && r.onPlayer === true],
  ["an article with one small video does not", r.articleShown === false],
  ["an audio player gets the button above it", r.audShown === true && r.audAbove === true],
  ["the bottom-left position puts the button in that corner", r.cornerBL === true],
  ["the shortcut finds the video", r.candidate?.area > 0],
  ["the shortcut opens the video's menu", ["1080p", "Download this video"].every((t) => r.shortcutItems?.includes(t))],
  ["arrow keys move through the menu", r.arrowMoved === true],
  ["hide on this site is saved", Array.isArray(r.offSites) && r.offSites.length === 1],
  ["hidden right away and afterwards", r.hiddenNow === true && r.bigAfterOff === false],
];
let failed = 0;
for (const [name, ok] of checks) {
  console.log(`${ok ? "ok  " : "FAIL"} ${name}`);
  if (!ok) failed++;
}
if (failed) {
  console.log(JSON.stringify(r, null, 1));
  process.exit(1);
}
console.log(`overlay: ${checks.length} checks passed`);
