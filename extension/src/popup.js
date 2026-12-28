const api = globalThis.browser ?? globalThis.chrome;
const $ = (id) => document.getElementById(id);

function ask(msg) {
  return new Promise((resolve) => api.runtime.sendMessage(msg, (r) => resolve(r || { ok: false })));
}

function setStatus(ok, text) {
  const el = $("status");
  el.textContent = "";
  const dot = document.createElement("span");
  dot.className = `dot ${ok ? "ok" : "bad"}`;
  const b = document.createElement("b");
  b.textContent = text;
  el.append(dot, b);
}

async function init() {
  const s = await ask({ type: "status" });
  $("enabled").checked = s.enabled !== false;
  if (s.ok && s.service) setStatus(true, `Connected · SDM ${s.version}`);
  else if (s.ok) setStatus(false, "SDM is installed but not running");
  else setStatus(false, s.error || "SDM not found — install the app first");
}

api.storage.local.get({ overlay: true, overlayImages: true }).then((v) => {
  $("overlay").checked = v.overlay !== false;
  $("overlayImages").checked = v.overlayImages !== false;
});
$("overlay").addEventListener("change", (e) => api.storage.local.set({ overlay: e.target.checked }));
api.storage.local.get({ overlayPos: "tr" }).then((v) => {
  $("overlayPos").value = ["tr", "tl", "br", "bl"].includes(v.overlayPos) ? v.overlayPos : "tr";
});
$("overlayPos").addEventListener("change", (e) => api.storage.local.set({ overlayPos: e.target.value }));
// The shortcut as the user set it (chrome://extensions/shortcuts), or that there is none.
api.commands?.getAll?.().then((all) => {
  const c = all.find((x) => x.name === "media-menu");
  $("shortcutHint").textContent = c?.shortcut ? `${c.shortcut} opens the menu for the video on the page.` : "Set a key to open the menu for the video on the page in the browser's extension shortcuts.";
}, () => {});
$("overlayImages").addEventListener("change", (e) => api.storage.local.set({ overlayImages: e.target.checked }));

// The buttons can be hidden per site (from their own menu); this turns them back on.
async function initSite() {
  const [tab] = await api.tabs.query({ active: true, currentWindow: true });
  let site = "";
  try {
    const u = new URL(tab?.url || "");
    if (/^https?:$/.test(u.protocol)) site = u.hostname.toLowerCase();
  } catch { /* not a web page */ }
  if (!site) return;
  const v = await api.storage.local.get({ overlayOffSites: [] });
  const off = Array.isArray(v.overlayOffSites) ? v.overlayOffSites : [];
  $("siteName").textContent = site;
  $("overlaySite").checked = !off.includes(site);
  $("siteRow").hidden = false;
  $("overlaySite").addEventListener("change", async (e) => {
    const cur = (await api.storage.local.get({ overlayOffSites: [] })).overlayOffSites || [];
    const next = e.target.checked ? cur.filter((s) => s !== site) : [...new Set([...cur, site])];
    await api.storage.local.set({ overlayOffSites: next });
  });
}
initSite();
$("enabled").addEventListener("change", (e) => ask({ type: "setEnabled", enabled: e.target.checked }));
$("open").addEventListener("click", async () => {
  const r = await ask({ type: "show" });
  if (r.ok) window.close();
  else $("msg").textContent = r.error || "Could not open SDM";
});
$("grab").addEventListener("click", async () => {
  $("msg").textContent = "Collecting links…";
  const r = await ask({ type: "grabPage" });
  $("msg").textContent = r.ok ? `Opened ${r.links ?? 0} link(s) in SDM — pick what to download there` : r.error || "Nothing sent";
});

$("grabImages").addEventListener("click", async () => {
  $("msg").textContent = "Collecting images…";
  const r = await ask({ type: "grabPage", images: true });
  $("msg").textContent = r.ok ? `Opened ${r.links ?? 0} image(s) in SDM — untick what you don't want there` : r.error || "Nothing sent";
});

async function loadStreams() {
  const r = await ask({ type: "streams" });
  if (r.pageBlocked) $("pageVideo").hidden = true;
  const list = r.streams || [];
  if (!list.length) return;
  $("videos").hidden = false;
  const ul = $("streamList");
  ul.textContent = "";
  list.forEach((s, i) => {
    const li = document.createElement("li");
    const label = document.createElement("span");
    let name = s.url;
    try { name = new URL(s.url).pathname.split("/").slice(-2).join("/"); } catch { /* keep url */ }
    label.textContent = `${i === 0 ? "★ " : ""}${name}`;
    label.title = s.url;
    const b = document.createElement("button");
    b.textContent = "Download";
    b.addEventListener("click", async () => {
      const res = await ask({ type: "downloadStream", url: s.url });
      $("msg").textContent = res.ok ? "Sent to SDM" : res.error || "Failed";
    });
    li.append(label, b);
    ul.append(li);
  });
}

$("pageVideo").addEventListener("click", async () => {
  $("msg").textContent = "Sending page to SDM…";
  const r = await ask({ type: "downloadPage" });
  $("msg").textContent = r.ok ? "Sent to SDM (video page)" : r.error || "Failed";
});

init();
loadStreams();
