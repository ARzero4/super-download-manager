// End to end, live: the browser's download button on a real YouTube video, all the way
// to a finished file. Uses the installed SDM (scripts/install-dev.ps1) in a private
// instance of its own: its own data folder (LOCALAPPDATA) and pipe (USERNAME), its own
// downloads folder; the user's SDM, its list and settings are not touched. The browser
// is a throwaway headless Edge profile with the built extension (extension/dist/chromium).
//
// Checks, timed:
//  - the button is the same size everywhere and opens the qualities at once (from the
//    page's player, no yt-dlp run);
//  - a picked quality is downloaded at that quality (ffprobe reads the height);
//  - the download starts soon: SDM read the video while the menu was open.
//
// Usage: node tests/e2e_youtube.mjs   (exit code 0 = pass; needs network)
import { spawn, execFileSync } from "node:child_process";
import { mkdtempSync, rmSync, mkdirSync, existsSync, linkSync, copyFileSync, readdirSync, statSync, readFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { connect } from "node:net";
import { join, dirname } from "node:path";
import { fileURLToPath } from "node:url";

const root = join(dirname(fileURLToPath(import.meta.url)), "..");
const VIDEO = "https://www.youtube.com/watch?v=jNQXAC9IVRw"; // "Me at the zoo", 19 s
const PICK = "240p";
const appDir = join(process.env.LOCALAPPDATA, "Programs", "SuperDownloadManager");
const realTools = join(process.env.LOCALAPPDATA, "SuperDownloadManager", "tools");
const edge = ["C:/Program Files (x86)/Microsoft/Edge/Application/msedge.exe", "C:/Program Files/Microsoft/Edge/Application/msedge.exe"].find(existsSync);
if (!edge || !existsSync(join(appDir, "sdm.exe"))) {
  console.log("SKIP: needs Edge and an installed SDM");
  process.exit(0);
}

const T = mkdtempSync(join(tmpdir(), "sdm-e2e-"));
const env = { ...process.env, LOCALAPPDATA: join(T, "la"), USERNAME: `sdme2e${process.pid}` };
const dl = join(T, "downloads");
mkdirSync(dl, { recursive: true });
// The helper tools, shared with the real install (hard links: no copies, no downloads).
const tools = join(env.LOCALAPPDATA, "SuperDownloadManager", "tools");
mkdirSync(tools, { recursive: true });
for (const f of existsSync(realTools) ? readdirSync(realTools) : []) {
  if (!/\.exe$/i.test(f)) continue;
  try { linkSync(join(realTools, f), join(tools, f)); } catch { copyFileSync(join(realTools, f), join(tools, f)); }
}
const wait = (ms) => new Promise((r) => setTimeout(r, ms));
const checks = [];
const check = (name, ok, info) => checks.push([name, !!ok, info]);
let browser;
let sdm;
let sdmLog = ""; // the headless service logs to stderr
const killTree = (p) => { if (p && p.exitCode == null) try { execFileSync("taskkill", ["/PID", String(p.pid), "/T", "/F"], { stdio: "ignore" }); } catch { /* gone */ } };
// Edge's helpers (crash handler, utilities) can outlive the browser's process tree: stop
// every process started with this test's folder in its command line.
const killLeftovers = () => {
  const tag = T.split(/[\/]/).pop();
  try {
    execFileSync("powershell", ["-NoProfile", "-Command", `Get-CimInstance Win32_Process | Where-Object { $_.CommandLine -like '*${tag}*' -and $_.ProcessId -ne $PID } | ForEach-Object { Stop-Process -Id $_.ProcessId -Force -ErrorAction SilentlyContinue }`], { stdio: "ignore" });
  } catch { /* nothing to stop */ }
};
// Whatever hangs, nothing is left running or on disk.
setTimeout(() => {
  console.log("FAIL the test took over 5 minutes");
  killTree(browser);
  killTree(sdm);
  killLeftovers();
  for (let i = 0; i < 5; i++) try { rmSync(T, { recursive: true, force: true }); break; } catch { execFileSync("cmd", ["/c", "timeout", "/t", "1"], { stdio: "ignore" }); }
  process.exit(1);
}, 300000).unref();
// SDM's local JSON-RPC connection (the private instance's pipe).
const pipe = "\\\\.\\pipe\\sdm.v1." + env.USERNAME;
let rpcSock;
let rpcN = 0;
const rpcPend = new Map();
async function rpc(method, params = null) {
  if (!rpcSock) {
    const sock = connect(pipe);
    await new Promise((r, j) => { sock.once("connect", r); sock.once("error", j); });
    let buf = "";
    sock.on("data", (d) => {
      buf += d;
      let i;
      while ((i = buf.indexOf("\n")) >= 0) {
        const m = JSON.parse(buf.slice(0, i));
        buf = buf.slice(i + 1);
        if (m.id != null) rpcPend.get(m.id)?.(m);
      }
    });
    rpcSock = sock;
  }
  const id = ++rpcN;
  return new Promise((r, j) => {
    const timer = setTimeout(() => { rpcPend.delete(id); j(new Error(`${method} timed out`)); }, 15000);
    rpcPend.set(id, (m) => { clearTimeout(timer); return m.error ? j(new Error(m.error.message)) : r(m.result); });
    rpcSock.write(JSON.stringify({ jsonrpc: "2.0", id, method, params }) + "\n");
  });
}
try {
  // The private SDM: downloads go to the temp folder, without the confirm dialog.
  // Headless: no window or tray icon on the user's screen.
  sdm = spawn(join(appDir, "sdm.exe"), ["--headless"], { env, stdio: ["ignore", "ignore", "pipe"] });
  sdm.stderr.on("data", (d) => (sdmLog += d));
  for (let i = 0; i < 40; i++) {
    await wait(250);
    try { await rpc("settings.get"); break; } catch { rpcSock = null; }
  }
  const settings = await rpc("settings.get");
  await rpc("settings.set", { ...settings, download_dir: dl, ask_before_download: false });

  const port = 9350 + (process.pid % 40);
  browser = spawn(edge, ["--headless=new", `--remote-debugging-port=${port}`, `--user-data-dir=${join(T, "edge")}`, "--mute-audio", "--window-size=1400,1000",
    `--load-extension=${join(root, "extension/dist/chromium")}`, `--disable-extensions-except=${join(root, "extension/dist/chromium")}`, VIDEO], { env, stdio: "ignore" });
  let page;
  for (let i = 0; i < 60 && !page; i++) {
    await wait(500);
    try { page = (await (await fetch(`http://127.0.0.1:${port}/json`)).json()).find((t) => t.type === "page" && /youtube\.com/.test(t.url)); } catch { /* not up yet */ }
  }
  if (!page) throw new Error("Edge did not open the page");
  const ws = new WebSocket(page.webSocketDebuggerUrl);
  await new Promise((r, j) => { ws.addEventListener("open", r); ws.addEventListener("error", j); });
  let n = 0;
  const pend = new Map();
  ws.addEventListener("message", (e) => { const m = JSON.parse(e.data); pend.get(m.id)?.(m); });
  // Every browser call gives up after 20 s (a crashed or reloading page never answers).
  const call = (method, params = {}) => new Promise((r) => {
    const id = ++n;
    const timer = setTimeout(() => { pend.delete(id); r({ id, error: { message: `${method} timed out` } }); }, 20000);
    pend.set(id, (m) => { clearTimeout(timer); r(m); });
    ws.send(JSON.stringify({ id, method, params }));
  });
  const contexts = [];
  ws.addEventListener("message", (e) => { const m = JSON.parse(e.data); if (m.method === "Runtime.executionContextCreated") contexts.push(m.params.context); });
  await call("Runtime.enable");
  // A fresh profile's first YouTube visit reloads itself once (?themeRefresh=1): wait
  // until the page has stopped navigating before touching it.
  let lastNav = Date.now();
  ws.addEventListener("message", (e) => { const m = JSON.parse(e.data); if (m.method === "Page.frameNavigated" && !m.params.frame.parentId) lastNav = Date.now(); });
  await call("Page.enable");
  const ev = async (expression) => (await call("Runtime.evaluate", { expression, returnByValue: true })).result?.result?.value;
  const move = (x, y) => call("Input.dispatchMouseEvent", { type: "mouseMoved", x, y });
  const click = async (x, y) => {
    await move(x, y);
    await call("Input.dispatchMouseEvent", { type: "mousePressed", x, y, button: "left", clickCount: 1 });
    await call("Input.dispatchMouseEvent", { type: "mouseReleased", x, y, button: "left", clickCount: 1 });
  };
  // The overlay is a closed shadow root: the DOM domain reads through it.
  const overlay = async () => {
    const doc = await call("DOM.getDocument", { depth: -1, pierce: true });
    const out = { texts: [], btn: null, items: [] };
    const walk = (nd, inside, item) => {
      if (nd.nodeName === "STYLE") return;
      const here = inside || nd.nodeName === "SDM-VIDEO-OVERLAY";
      const attrs = nd.attributes || [];
      const cls = attrs[attrs.indexOf("class") + 1] || "";
      let it = item;
      if (here && nd.nodeName === "BUTTON" && cls.split(" ").includes("btn")) out.btn = nd.backendNodeId;
      if (here && nd.nodeName === "DIV" && cls.split(" ").includes("wrap")) out.shown = /display:\s*flex/.test(attrs[attrs.indexOf("style") + 1] || "");
      if (here && cls.split(" ").includes("group")) out.from = attrs[attrs.indexOf("data-from") + 1] || null;
      if (nd.nodeName === "SDM-VIDEO-OVERLAY" && attrs.includes("data-dbg")) out.dbg = attrs[attrs.indexOf("data-dbg") + 1];
      if (here && nd.nodeName === "BUTTON" && cls.split(" ").includes("item")) out.items.push((it = { id: nd.backendNodeId, text: [] }));
      if (here && nd.nodeType === 3 && nd.nodeValue.trim()) {
        out.texts.push(nd.nodeValue.trim());
        it?.text.push(nd.nodeValue.trim());
      }
      for (const c of [...(nd.children || []), ...(nd.shadowRoots || [])]) walk(c, here, it);
    };
    if (doc.result?.root) walk(doc.result.root, false, null);
    return out;
  };
  const center = async (backendNodeId) => {
    const q = (await call("DOM.getBoxModel", { backendNodeId })).result?.model;
    if (!q) return null;
    const c = q.content;
    return { x: (c[0] + c[2]) / 2, y: (c[1] + c[5]) / 2, w: q.width, h: q.height };
  };

  let box;
  for (let i = 0; i < 60 && !box; i++) {
    await wait(1000);
    box = await ev(`(() => { const p = document.querySelector('#movie_player'); const v = p && p.querySelector('video');
      if (!v || !p.getPlayerResponse?.()?.streamingData) return null; window.scrollTo(0, 0); const r = p.getBoundingClientRect(); return r.width && r.top >= 0 ? { x: r.left, y: r.top, w: r.width, h: r.height } : null; })()`);
  }
  if (!box) throw new Error("the YouTube player did not load");
  for (let i = 0; i < 40 && Date.now() - lastNav < 4000; i++) await wait(500);
  // The first visit of a fresh profile reloads itself (?themeRefresh=1), sometimes late:
  // open the video again now that it has settled; a second visit does not.
  await call("Page.navigate", { url: VIDEO });
  await wait(2000);
  for (let i = 0; i < 40 && Date.now() - lastNav < 4000; i++) await wait(500);
  box = null;
  for (let i = 0; i < 40 && !box; i++) {
    await wait(500);
    box = await ev(`(() => { const p = document.querySelector('#movie_player'); const v = p && p.querySelector('video');
      if (!v || !p.getPlayerResponse?.()?.streamingData) return null; window.scrollTo(0, 0); const r = p.getBoundingClientRect(); return r.width && r.top >= 0 ? { x: r.left, y: r.top, w: r.width, h: r.height } : null; })()`);
  }
  if (!box) throw new Error("the YouTube player did not load after the page settled");
  await wait(1500);
  // YouTube may still swap the page in (a new document) after the player shows: keep
  // moving over the player until the button is there.
  let o;
  for (let i = 0; i < 20; i++) {
    await move(box.x + box.w / 2 + (i % 2) * 6, box.y + box.h / 2 + (i % 3) * 4);
    await wait(400);
    o = await overlay();
    if (o.btn) break;
  }
  check("the button appears on the video", o.btn, await ev(`(() => { const x = ${box.x + box.w / 2}, y = ${box.y + box.h / 2};
    return { box: ${JSON.stringify(box)}, overlay: !!document.querySelector("sdm-video-overlay"), ad: !!document.querySelector(".ad-showing"), url: location.href,
      stack: document.elementsFromPoint(x, y).slice(0, 10).map((e) => e.tagName + "." + String(e.className).slice(0, 40)) }; })()`));
  const b = o.btn && (await center(o.btn));
  check("the button is 136 × 34", b && Math.round(b.w) === 136 && Math.round(b.h) === 34, b);

  // The click opens the menu. YouTube re-drawing its player just then hides the button
  // and the click lands on the player instead: hover and click again (up to 3 times).
  let listed = null;
  let t0 = 0;
  for (let attempt = 0; attempt < 3 && listed == null; attempt++) {
    for (let i = 0; i < 20 && !(o.btn && o.shown); i++) {
      await move(box.x + box.w / 2 + (i % 2) * 6, box.y + box.h / 2 + (i % 3) * 4);
      await wait(400);
      o = await overlay();
    }
    const at = o.btn && (await center(o.btn));
    if (!at) continue;
    t0 = Date.now();
    await click(at.x, at.y);
    for (let i = 0; i < 20 && o.texts.length < 2; i++) {
      await wait(50);
      o = await overlay();
    }
    if (o.texts.length < 2) {
      console.log(`click ${attempt + 1} opened no menu; again`);
      continue;
    }
    let reloaded = false;
    for (let i = 0; i < 600; i++) {
      if (o.items.some((it) => it.text[0] === PICK)) { listed = Date.now() - t0; break; }
      if (!o.btn) { reloaded = true; break; } // the page was replaced: start over
      await wait(50);
      o = await overlay();
    }
    if (reloaded) {
      console.log(`the page reloaded after click ${attempt + 1}; again`);
      continue;
    }
    break;
  }
  console.log(`qualities listed ${listed} ms after the click (from ${o.from}): ${o.items.map((it) => it.text[0]).join(", ")}`);
  if (o.dbg) console.log(`page timings (start@ms+took): ${o.dbg}; click at ${Math.round(await ev("performance.now()") - (Date.now() - t0))}`);
  if (!(listed < 1000)) {
    const src = readFileSync(join(root, "extension/src/youtube.js"), "utf8");
    console.log("page read now:", JSON.stringify(await ev(`(() => { ${src}; const { youtubeId, readYouTubePlayer, youtubeChoices } = sdmYouTube; delete globalThis.sdmYouTube;
      const id = youtubeId(location.href); const d = readYouTubePlayer(id);
      return { id, found: !!d, n: d && d.formats.length, live: d && d.live, choices: d && youtubeChoices(d).map((c) => c.key),
        players: [...document.querySelectorAll(".html5-video-player, #movie_player, #shorts-player")].map((p) => { try { const r = p.getPlayerResponse(); return (r && r.videoDetails && r.videoDetails.videoId) + ":" + !!(r && r.streamingData); } catch (e) { return "err " + e.message; } }),
        init: window.ytInitialPlayerResponse && window.ytInitialPlayerResponse.videoDetails && window.ytInitialPlayerResponse.videoDetails.videoId }; })()`)));
  }
  check("the qualities are listed within a second", listed != null && listed < 1000, o.texts);

  // Look at the list like a person would, then pick.
  await wait(2500);
  const item = o.items.find((it) => it.text[0] === PICK);
  const c = await center(item.id);
  const picked = Date.now();
  await click(c.x, c.y);
  let label = "";
  for (let i = 0; i < 40; i++) {
    await wait(100);
    label = (await overlay()).texts[0];
    if (label === "Sent to SDM" || label === "Failed") break;
  }
  check("SDM took the download", label === "Sent to SDM", (await overlay()).texts);

  // Watch the private SDM until the file is there.
  let row = null;
  let firstBytes = null;
  for (let i = 0; i < 240; i++) {
    await wait(500);
    row = (await rpc("list")).pop() || null;
    if (row && firstBytes == null && row.downloaded > 0) firstBytes = Date.now() - picked;
    if (row && /completed|failed|error/i.test(String(row.status))) break;
  }
  const done = Date.now() - picked;
  console.log(`added: ${row?.url} (${row?.kind})`);
  console.log(`download: first bytes ${firstBytes} ms after the pick, ${row?.status} after ${done} ms`);
  check("the download completed", /completed/i.test(String(row?.status)), row);
  // SDM's log says how often yt-dlp read the page and whether the download reused it.
  const log = sdmLog.replace(/\x1b\[[0-9;]*m/g, "").split(/\r?\n/).filter((l) => /yt-dlp/.test(l));
  if (process.env.SDM_E2E_LOG) for (const l of log) console.log("log:", l.slice(0, 300));
  check("yt-dlp read the page once (while the menu was open)", log.filter((l) => /yt-dlp read the page/.test(l)).length === 1, log.slice(-6));
  check("the download used that reading", log.some((l) => /page reading/.test(l) && /kept=true/.test(l)), log.slice(-6));
  const file = row?.file_path && existsSync(row.file_path) ? row.file_path : null;
  if (file) {
    const probe = JSON.parse(execFileSync(join(tools, "ffprobe.exe"), ["-v", "error", "-select_streams", "v:0", "-show_entries", "stream=height", "-of", "json", file], { encoding: "utf8" }));
    const h = probe.streams?.[0]?.height;
    console.log(`file: ${file.split(/[\\/]/).pop()} (${statSync(file).size} bytes, ${h} lines)`);
    check(`it is the picked quality (${PICK})`, h === parseInt(PICK, 10), probe);
    check("it was saved in the private downloads folder", file.startsWith(dl));
  } else {
    check("the file is there", false, row);
  }
  ws.close();
} catch (e) {
  check(`no error (${e.message})`, false);
} finally {
  killTree(browser);
  try { await Promise.race([rpc("quit"), wait(3000)]); } catch { /* not running */ }
  rpcSock?.destroy();
  killTree(sdm);
  await wait(3000);
  killLeftovers();
  // Edge's helpers may hold the profile for a moment after they are stopped.
  for (let i = 0; i < 10 && existsSync(T); i++) {
    try { rmSync(T, { recursive: true, force: true }); } catch { await wait(1000); }
  }
}

let failed = 0;
for (const [name, ok, info] of checks) {
  console.log(`${ok ? "ok  " : "FAIL"} ${name}`);
  if (!ok) {
    failed++;
    if (info !== undefined) console.log("     " + JSON.stringify(info).slice(0, 600));
  }
}
if (failed) process.exit(1);
console.log(`e2e youtube: ${checks.length} checks passed`);
