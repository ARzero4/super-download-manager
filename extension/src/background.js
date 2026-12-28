// Super Download Manager — background (MV3 service worker on Chromium, event page on Firefox).
//
// Capture flow (never loses a download):
//   1. webRequest records the real request headers (incl. cookies via extraHeaders).
//   2. downloads.onDeterminingFilename holds the browser's download (return true).
//   3. We hand the request to SDM through the native host and wait for an explicit ack.
//   4. Only after SDM accepted it do we cancel + erase the browser's copy; on any failure
//      or timeout the browser simply continues its own download.

import "./youtube.js"; // a plain script: it leaves `sdmYouTube`

const { readYouTubePlayer, youtubeChoices, youtubeId } = globalThis.sdmYouTube;

const api = globalThis.browser ?? globalThis.chrome;
const HOST = "com.superdownloadmanager.host";
const HANDOFF_TIMEOUT_MS = 8000;
const HEADER_TTL_MS = 5 * 60 * 1000;
const HEADER_CACHE_MAX = 400;

const DEFAULT_EXTENSIONS = [
  "zip", "rar", "7z", "gz", "tar", "xz", "bz2", "iso", "img", "exe", "msi", "msix", "dmg", "pkg", "deb",
  "rpm", "apk", "appimage", "pdf", "epub", "mp4", "mkv", "avi", "mov", "webm", "mp3", "flac", "wav", "m4a",
  "ogg", "bin", "torrent",
];

const state = {
  port: null,
  corr: 1,
  pending: new Map(),
  hostOk: null,
  config: { minSize: 0, extensions: DEFAULT_EXTENSIONS, skipSites: [] },
  /** When the config was last asked for (ms). */
  configAt: 0,
  enabled: true,
};

/** url -> { headers, method, at } */
const requestInfo = new Map();
/** url -> { body (base64), at }: form bodies of recent POST navigations (downloads started by a form). */
const formBodies = new Map();
const FORM_MAX = 1024 * 1024;
/** urls the user asked to bypass (Alt+click) -> expiry */
const bypass = new Map();
/** tabId -> Map(url -> { url, info, at }) of HLS playlists seen on that tab */
const streams = new Map();

// Store builds (`node build.mjs` makes dist/store-*) don't offer YouTube downloads (store
// policy; there the desktop app handles such pages: Add URL -> "video page"). The
// sideloaded build hands them to the app's yt-dlp like any other site.
const STORE_BUILD = false;
const NO_MEDIA_HOSTS = /(^|\.)(youtube\.com|youtu\.be|googlevideo\.com|youtube-nocookie\.com)$/i;

/** Sites whose media the extension doesn't offer (only in store builds). */
function mediaBlocked(url) {
  return STORE_BUILD && NO_MEDIA_HOSTS.test(hostOf(url || ""));
}

function isHlsUrl(u) {
  return /\.m3u8?(\?|#|$)/i.test(u);
}

function isDashUrl(u) {
  return /\.mpd(\?|#|$)/i.test(u);
}

function noteStream(tabId, url, info, kind = "hls") {
  if (tabId == null || tabId < 0 || mediaBlocked(url)) return;
  let m = streams.get(tabId);
  if (!m) streams.set(tabId, (m = new Map()));
  if (m.has(url)) return;
  if (m.size >= 20) m.delete(m.keys().next().value);
  m.set(url, { url, info, kind, at: Date.now() });
  const action = api.action ?? api.browserAction;
  action?.setBadgeText({ tabId, text: String(m.size) });
  action?.setBadgeBackgroundColor?.({ tabId, color: "#1f6fd1" });
}

// ------------------------------------------------------------------ native host

/** Listing a video page's qualities runs yt-dlp (and may first install it): allow time. */
const QUALITIES_TIMEOUT_MS = 120000;
/** Quality lists SDM found, by kind and address, kept this long (the menu opens at once). */
const QUALITIES_TTL_MS = 10 * 60 * 1000;
/** Lookups started early (the pointer rests on a video) run at most this many at once. */
const QUALITIES_PREFETCH_MAX = 2;
const qualityCache = new Map(); // "kind url" -> { at, result } | { promise }

/**
 * A video's qualities for the page's download button. A YouTube video is read from the
 * page's own player: instant, with exact sizes. Anything else asks SDM (yt-dlp for a
 * video page, the manifest for a stream) once; the answer is kept, and a lookup already
 * running is shared, so a click after an early lookup (`prefetch`) gets it at once.
 */
async function overlayQualities(msg, sender) {
  const url = String(msg.url || "");
  const kind = ["hls", "dash", "media"].includes(msg.kind) ? msg.kind : null;
  if (!/^https?:/i.test(url) || !kind) return { ok: false, error: "nothing to list" };
  if (mediaBlocked(url)) return { ok: false, error: "Not available for this site" };
  if (kind === "media") {
    const page = await youtubeFromPage(url, sender);
    if (page) {
      // SDM reads the video meanwhile (yt-dlp, 10-20 s) and keeps the reading, so the
      // download starts at once when a quality is picked. Early (hover) only for the
      // page's own video, not for every thumbnail preview.
      if (!msg.prefetch || samePage(url, sender.tab?.url)) sdmQualities(kind, url, sender, true).catch(() => {});
      return page;
    }
  }
  return sdmQualities(kind, url, sender, !!msg.prefetch);
}

function samePage(a, b) {
  return !!a && !!b && a.split("#")[0] === b.split("#")[0];
}

/** SDM's lookup, kept and shared (see overlayQualities); `early` ones may be turned away. */
async function sdmQualities(kind, url, sender, early) {
  const key = `${kind} ${url}`;
  const hit = qualityCache.get(key);
  if (hit?.result && Date.now() - hit.at < QUALITIES_TTL_MS) return hit.result;
  if (hit?.promise) return hit.promise;
  if (early && [...qualityCache.values()].filter((v) => v.promise).length >= QUALITIES_PREFETCH_MAX) {
    return { ok: false, error: "busy" };
  }
  const promise = (async () => {
    try {
      const r = await send({ type: "qualities", kind, url, ...(await overlaySession(url, sender)) }, QUALITIES_TIMEOUT_MS);
      return r.ok ? { ok: true, title: r.title || null, choices: Array.isArray(r.choices) ? r.choices : [] } : { ok: false, error: r.error || "failed" };
    } catch (e) {
      return { ok: false, error: e.message };
    }
  })();
  qualityCache.set(key, { promise });
  const result = await promise;
  if (result.ok) qualityCache.set(key, { at: Date.now(), result });
  else qualityCache.delete(key);
  if (qualityCache.size > 50) qualityCache.delete(qualityCache.keys().next().value);
  return result;
}

/** A YouTube video's qualities read from the player in the sender's page, or null. */
async function youtubeFromPage(url, sender) {
  const id = youtubeId(url);
  const tabId = sender.tab?.id;
  if (!id || tabId == null || !api.scripting?.executeScript) return null;
  // A player still loading has no data yet: look again shortly before asking SDM.
  for (let attempt = 0; attempt < 3; attempt++) {
    if (attempt) await new Promise((r) => setTimeout(r, 500));
    try {
      const [r] = await api.scripting.executeScript({
        target: { tabId, frameIds: [sender.frameId ?? 0] },
        world: "MAIN",
        func: readYouTubePlayer,
        args: [id],
      });
      const data = r?.result;
      if (data?.live) return null;
      const choices = youtubeChoices(data);
      if (choices.length) return { ok: true, title: data.title || null, choices, from: "page" };
    } catch {
      return null; // the page changed or refused: SDM looks it up
    }
  }
  return null;
}

/** Referrer, cookies, user agent and headers for a link from the page's download button. */
async function overlaySession(url, sender) {
  const info = lookup(url) || streams.get(sender.tab?.id)?.get(url)?.info || null;
  return {
    referrer: sender.url || sender.tab?.url || null,
    cookies: pickHeader(info, "cookie") || (await cookieString(url)) || null,
    userAgent: pickHeader(info, "user-agent") || navigator.userAgent,
    headers: forwardHeaders(info),
  };
}

function connect() {
  if (state.port) return state.port;
  try {
    state.port = api.runtime.connectNative(HOST);
  } catch (e) {
    state.port = null;
    setHostOk(false);
    return null;
  }
  state.port.onMessage.addListener((msg) => {
    const p = state.pending.get(msg?.corr);
    if (p) {
      state.pending.delete(msg.corr);
      p.resolve(msg);
    }
  });
  state.port.onDisconnect.addListener(() => {
    const err = api.runtime.lastError?.message || "native host disconnected";
    state.port = null;
    for (const p of state.pending.values()) p.reject(new Error(err));
    state.pending.clear();
    setHostOk(false);
  });
  return state.port;
}

/**
 * Send a message to the host and wait for its answer. With `cancelOnTimeout` (captures
 * the browser keeps downloading itself when SDM is too slow), a timeout also tells the
 * host to take the capture back once it gets through, so the file isn't fetched twice.
 */
function send(msg, timeoutMs = HANDOFF_TIMEOUT_MS, { cancelOnTimeout = false } = {}) {
  return new Promise((resolve, reject) => {
    const port = connect();
    if (!port) return reject(new Error("Super Download Manager is not installed"));
    const corr = state.corr++;
    const timer = setTimeout(() => {
      state.pending.delete(corr);
      if (cancelOnTimeout) {
        try { state.port?.postMessage({ type: "cancel", ref: corr, corr: state.corr++ }); } catch { /* host gone: nothing was added */ }
      }
      reject(new Error("timed out waiting for Super Download Manager"));
    }, timeoutMs);
    state.pending.set(corr, {
      resolve: (v) => { clearTimeout(timer); setHostOk(true); resolve(v); },
      reject: (e) => { clearTimeout(timer); reject(e); },
    });
    try {
      port.postMessage({ ...msg, corr });
    } catch (e) {
      clearTimeout(timer);
      state.pending.delete(corr);
      reject(e);
    }
  });
}

function setHostOk(ok) {
  if (state.hostOk === ok) return;
  state.hostOk = ok;
  const action = api.action ?? api.browserAction;
  action?.setBadgeText({ text: ok ? "" : "!" });
  action?.setBadgeBackgroundColor?.({ color: "#d13438" });
}

function normalizeConfig(r) {
  return {
    minSize: Number(r?.minSize) || 0,
    extensions: Array.isArray(r?.extensions) && r.extensions.length ? r.extensions : DEFAULT_EXTENSIONS,
    skipSites: Array.isArray(r?.skipSites) ? r.skipSites.map((s) => String(s).trim().toLowerCase()).filter(Boolean) : [],
  };
}

async function refreshConfig() {
  state.configAt = Date.now();
  try {
    const r = await send({ type: "config" });
    if (r.type === "config") {
      state.config = normalizeConfig(r);
      // Kept, so a worker the browser just woke for a download decides with it at once.
      try { await api.storage.local.set({ config: state.config }); } catch { /* storage unavailable */ }
    }
  } catch {
    /* host not available yet */
  }
}

/**
 * Settles once the saved switch and config are loaded. A service worker is often started
 * by the download event itself; deciding before this would ignore "off" and skip sites.
 * With no saved config yet (first run), SDM is asked, for at most a few seconds.
 */
const ready = (async () => {
  try {
    const v = await api.storage.local.get({ enabled: true, config: null });
    state.enabled = v.enabled !== false;
    if (v.config) {
      state.config = normalizeConfig(v.config);
      return;
    }
  } catch {
    /* storage unavailable: defaults */
  }
  await Promise.race([refreshConfig(), new Promise((r) => setTimeout(r, 3000))]);
})();

/** Ask SDM for its settings again when they may have changed (at most every 30 s). */
function refreshConfigSoon() {
  if (Date.now() - state.configAt > 30000) refreshConfig();
}

/** The host of a URL, lowercased ("" if it has none). */
function hostOf(url) {
  try {
    return new URL(url).hostname.toLowerCase();
  } catch {
    return "";
  }
}

/** "example.com" and "*.example.com" match example.com and every sub-domain. */
function siteMatches(host, pattern) {
  const p = pattern.replace(/^\*\./, "").replace(/^https?:\/\//, "").split("/")[0];
  return !!p && (host === p || host.endsWith("." + p));
}

/** The download's file or its page is on a site the user never wants captured. */
function onSkippedSite(item) {
  const sites = state.config.skipSites;
  if (!sites.length) return false;
  const hosts = [item.finalUrl, item.url, item.referrer].map(hostOf).filter(Boolean);
  return hosts.some((h) => sites.some((p) => siteMatches(h, p)));
}

// ------------------------------------------------------------------ header capture

function remember(url, info) {
  requestInfo.delete(url);
  requestInfo.set(url, { ...info, at: Date.now() });
  if (requestInfo.size > HEADER_CACHE_MAX) {
    requestInfo.delete(requestInfo.keys().next().value);
  }
}

function lookup(...urls) {
  for (const u of urls) {
    const v = u && requestInfo.get(u);
    if (v && Date.now() - v.at < HEADER_TTL_MS) return v;
  }
  return null;
}

const FILTER = { urls: ["<all_urls>"], types: ["main_frame", "sub_frame", "xmlhttprequest", "other", "media", "object"] };
function toBase64(bytes) {
  let s = "";
  for (let i = 0; i < bytes.length; i += 0x8000) s += String.fromCharCode(...bytes.subarray(i, i + 0x8000));
  return btoa(s);
}

/**
 * The bytes of a POST body as the browser reports it: raw parts as they are, form fields
 * re-encoded (urlencoded, or multipart with the request's own boundary).
 */
function formBytes(requestBody, contentType) {
  if (!requestBody) return null;
  if (requestBody.raw?.length) {
    const parts = requestBody.raw.map((p) => (p.bytes ? new Uint8Array(p.bytes) : null));
    if (parts.some((p) => !p)) return null; // a file part: can't replay
    const out = new Uint8Array(parts.reduce((n, p) => n + p.length, 0));
    let o = 0;
    for (const p of parts) { out.set(p, o); o += p.length; }
    return out;
  }
  const fd = requestBody.formData;
  if (!fd) return null;
  const enc = new TextEncoder();
  const boundary = /multipart\/form-data;.*boundary="?([^";]+)"?/i.exec(contentType || "")?.[1];
  if (boundary) {
    let text = "";
    for (const [k, vals] of Object.entries(fd)) {
      for (const v of vals) text += `--${boundary}\r\nContent-Disposition: form-data; name="${k}"\r\n\r\n${v}\r\n`;
    }
    return enc.encode(text + `--${boundary}--\r\n`);
  }
  const pairs = [];
  for (const [k, vals] of Object.entries(fd)) for (const v of vals) pairs.push(`${encodeURIComponent(k)}=${encodeURIComponent(v)}`);
  return enc.encode(pairs.join("&"));
}

function addHeaderListener() {
  // Remember form bodies so a download a form starts can be handed to SDM with its form.
  try {
    api.webRequest.onBeforeRequest.addListener((d) => {
      if (d.method !== "POST" || !d.requestBody) return;
      formBodies.set(d.url, { requestBody: d.requestBody, at: Date.now() });
      if (formBodies.size > 50) formBodies.delete(formBodies.keys().next().value);
    }, { urls: ["<all_urls>"], types: ["main_frame", "sub_frame"] }, ["requestBody"]);
  } catch { /* browser without requestBody support: forms stay with the browser */ }
  const cb = (d) => {
    const info = { headers: d.requestHeaders || [], method: d.method };
    remember(d.url, info);
    if (isHlsUrl(d.url)) noteStream(d.tabId, d.url, info);
    else if (isDashUrl(d.url)) noteStream(d.tabId, d.url, info, "dash");
  };
  try {
    api.webRequest.onSendHeaders.addListener(cb, FILTER, ["requestHeaders", "extraHeaders"]);
  } catch {
    api.webRequest.onSendHeaders.addListener(cb, FILTER, ["requestHeaders"]); // Firefox
  }
  // Playlists without a .m3u8 extension are recognised by their content type.
  api.webRequest.onHeadersReceived.addListener((d) => {
    const ct = d.responseHeaders?.find((h) => h.name.toLowerCase() === "content-type")?.value || "";
    if (/mpegurl/i.test(ct)) noteStream(d.tabId, d.url, lookup(d.url));
    else if (/dash\+xml/i.test(ct)) noteStream(d.tabId, d.url, lookup(d.url), "dash");
  }, FILTER, ["responseHeaders"]);
  // Downloads usually arrive via redirects; carry the original request's context along.
  api.webRequest.onBeforeRedirect.addListener((d) => {
    const prev = requestInfo.get(d.url);
    if (prev) remember(d.redirectUrl, prev);
  }, FILTER);
}
addHeaderListener();

const DROP_HEADERS = new Set([
  "host", "connection", "content-length", "range", "if-range", "accept-encoding", "upgrade-insecure-requests",
  "te", "keep-alive", "proxy-connection", "priority", "cookie", "referer", "user-agent",
]);

function pickHeader(info, name) {
  const h = info?.headers?.find((x) => x.name.toLowerCase() === name);
  return h?.value ?? null;
}

function forwardHeaders(info) {
  if (!info) return [];
  return info.headers
    .filter((h) => h.value != null && !DROP_HEADERS.has(h.name.toLowerCase()) && !h.name.toLowerCase().startsWith("sec-"))
    .map((h) => [h.name, h.value]);
}

async function cookieString(url) {
  try {
    const list = await api.cookies.getAll({ url });
    return list.map((c) => `${c.name}=${c.value}`).join("; ");
  } catch {
    return "";
  }
}

// ------------------------------------------------------------------ capture decision

/**
 * The extension that says what a file is, looking through multi-part suffixes (same rules
 * as sdm_proto::volumes::effective_ext): "x.part07.rar" and "x.r07" → "rar", "x.z03" → "zip",
 * "x.7z.002" → "7z", "movie.mkv.001" → "mkv", a bare "x.001" → "001".
 */
function extOf(name) {
  const base = (name || "").split(/[\\/]/).pop().split(/[?#]/)[0];
  const i = base.lastIndexOf(".");
  if (i <= 0) return "";
  const ext = base.slice(i + 1).toLowerCase();
  const stem = base.slice(0, i);
  if (/^[r-y]\d{2}$/.test(ext)) return "rar";
  if (/^z(\d{2}|\d{3})$/.test(ext) && Number(ext.slice(1)) >= 1) return "zip";
  if (/^\d{3,4}$/.test(ext) && Number(ext) >= 1) {
    const j = stem.lastIndexOf(".");
    const inner = j > 0 ? stem.slice(j + 1).toLowerCase() : "";
    return inner && /^[a-z0-9]{1,8}$/.test(inner) && !/^\d+$/.test(inner) ? inner : ext;
  }
  return ext;
}

/**
 * A file name for a link whose own path has none: file hosts often link to a download
 * page as "https://host/abc123#Name.part01.rar" (the part after # never reaches the
 * server), or show the name as the link text. Null when the path already names a file.
 */
function nameHint(url, text) {
  let u;
  try { u = new URL(url); } catch { return null; }
  let last = u.pathname.split("/").pop() || "";
  try { last = decodeURIComponent(last); } catch { /* keep raw */ }
  if (extOf(last)) return null;
  const fileLike = (s) => s && s.length <= 200 && !/[\\/:*?"<>|]/.test(s) && /\.[A-Za-z0-9]{1,8}$/.test(s) && extOf(s);
  let frag = u.hash.slice(1);
  try { frag = decodeURIComponent(frag); } catch { /* keep raw */ }
  if (fileLike(frag)) return frag;
  const t = (text || "").trim();
  return fileLike(t) ? t : null;
}

function baseName(path) {
  return (path || "").split(/[\\/]/).pop();
}

/** The form body of a POST download, base64, or null. */
function formFor(item, info) {
  if (!info || info.method !== "POST") return null;
  for (const u of [item.url, item.finalUrl]) {
    const f = u && formBodies.get(u);
    if (!f || Date.now() - f.at > HEADER_TTL_MS) continue;
    const bytes = formBytes(f.requestBody, pickHeader(info, "content-type"));
    if (bytes && bytes.length <= FORM_MAX) return toBase64(bytes);
  }
  return null;
}

function shouldCapture(item) {
  if (!state.enabled) return false;
  if (item.byExtensionId && item.byExtensionId === api.runtime.id) return false;
  const url = item.finalUrl || item.url || "";
  if (!/^https?:/i.test(url)) return false; // blob:, data:, filesystem: can't be handed off
  for (const u of [item.url, item.finalUrl]) {
    const until = u && bypass.get(u);
    if (until && until > Date.now()) {
      bypass.delete(u);
      return false;
    }
  }
  if (onSkippedSite(item)) return false;
  const info = lookup(item.finalUrl, item.url);
  // A form download can be replayed when its body was seen (and isn't huge or a file upload).
  if (info && info.method && info.method !== "GET" && !formFor(item, info)) return false;
  const size = item.fileSize > 0 ? item.fileSize : item.totalBytes;
  if (size > 0 && size < state.config.minSize) return false;
  const ext = extOf(item.filename) || extOf(url);
  if (state.config.extensions.length && !state.config.extensions.includes(ext)) return false;
  return true;
}

async function handoff(item) {
  const url = item.finalUrl || item.url;
  const info = lookup(item.finalUrl, item.url);
  const cookies = pickHeader(info, "cookie") || (await cookieString(url));
  const body = formFor(item, info);
  const msg = {
    type: "download",
    url,
    method: body ? "POST" : undefined,
    body: body || undefined,
    filename: baseName(item.filename) || null,
    referrer: item.referrer || pickHeader(info, "referer") || null,
    cookies: cookies || null,
    userAgent: pickHeader(info, "user-agent") || navigator.userAgent,
    headers: forwardHeaders(info),
  };
  const r = await send(msg, HANDOFF_TIMEOUT_MS, { cancelOnTimeout: true });
  if (r.type !== "ack" || !r.ok) throw new Error(r.error || "rejected");
  return r;
}

function dropBrowserCopy(id) {
  api.downloads.cancel(id, () => {
    void api.runtime.lastError;
    api.downloads.erase({ id }, () => void api.runtime.lastError);
  });
}

if (api.downloads.onDeterminingFilename) {
  // Chromium: hold the download until SDM answers.
  api.downloads.onDeterminingFilename.addListener((item, suggest) => {
    // Always answer asynchronously: the decision waits for the saved settings.
    ready
      .then(() => {
        refreshConfigSoon();
        if (!shouldCapture(item)) return;
        return handoff(item)
          .then(() => dropBrowserCopy(item.id))
          .catch((e) => console.warn("SDM handoff failed; browser keeps the download:", e.message));
      })
      .finally(() => {
        try { suggest(); } catch { /* already resolved */ }
      });
    return true;
  });
} else {
  // Firefox: no onDeterminingFilename. Pause, hand off, then cancel or resume.
  api.downloads.onCreated.addListener(async (item) => {
    await ready;
    refreshConfigSoon();
    if (!shouldCapture(item)) return;
    try { await api.downloads.pause(item.id); } catch { /* may already be done */ }
    try {
      await handoff(item);
      dropBrowserCopy(item.id);
    } catch (e) {
      console.warn("SDM handoff failed; browser keeps the download:", e.message);
      try { await api.downloads.resume(item.id); } catch { /* ignore */ }
    }
  });
}

// ------------------------------------------------------------------ context menus & link grabbing

function setupMenus() {
  api.contextMenus.removeAll(() => {
    api.contextMenus.create({ id: "sdm-link", title: "Download with Super Download Manager", contexts: ["link"] });
    api.contextMenus.create({ id: "sdm-media", title: "Download media with Super Download Manager", contexts: ["video", "audio", "image"] });
    api.contextMenus.create({ id: "sdm-selection", title: "Download selected links with SDM…", contexts: ["selection"] });
    api.contextMenus.create({ id: "sdm-page", title: "Download all links on this page with SDM…", contexts: ["page"] });
    api.contextMenus.create({ id: "sdm-images", title: "Download all images on this page with SDM…", contexts: ["page", "image"] });
  });
}

async function sendOne(url, referrer) {
  if (!/^(https?|ftps?):/i.test(url) && !/^magnet:\?/i.test(url)) return { ok: false, error: "only http(s), ftp(s) and magnet links can be downloaded" };
  try {
    const cookies = await cookieString(url);
    return await send({ type: "download", url, referrer, cookies, userAgent: navigator.userAgent, headers: [] });
  } catch (e) {
    return { ok: false, error: e.message };
  }
}

/**
 * Runs in every frame of the page: collect links, including those in open and closed
 * shadow roots, media sources and URLs written as plain text. With `selectionOnly`, only
 * links inside the selection. With `imagesOnly`, only pictures: the largest version of
 * each image the page shows (srcset, lazy-load attributes), links to image files and the
 * page's share image; icons and tracking pixels are left out. They come pre-ticked.
 */
function collectLinks(selectionOnly, imagesOnly = false) {
  const MAX = 5000;
  const out = new Map();
  const sel = selectionOnly ? window.getSelection() : null;
  const inSel = (el) => {
    if (!sel || sel.rangeCount === 0) return true;
    for (let i = 0; i < sel.rangeCount; i++) if (sel.getRangeAt(i).intersectsNode(el)) return true;
    return false;
  };
  const add = (url, text, kind, checked) => {
    if (out.size >= MAX || !url || !/^https?:/i.test(url) || out.has(url)) return;
    const l = { url, text: (text || "").trim().replace(/\s+/g, " ").slice(0, 200), kind };
    if (checked) l.checked = true;
    out.set(url, l);
  };
  const shadowOf = (el) => {
    try {
      if (globalThis.chrome?.dom?.openOrClosedShadowRoot) return globalThis.chrome.dom.openOrClosedShadowRoot(el);
    } catch { /* not a host */ }
    try {
      if (el.openOrClosedShadowRoot) return el.openOrClosedShadowRoot(); // Firefox
    } catch { /* not a host */ }
    return el.shadowRoot || null;
  };
  const roots = [document];
  for (let r = 0; r < roots.length && roots.length < 2000; r++) {
    for (const el of roots[r].querySelectorAll("*")) {
      const sr = shadowOf(el);
      if (sr && !roots.includes(sr)) roots.push(sr);
    }
  }
  if (imagesOnly) {
    const IMAGE_EXT = /\.(jpe?g|png|gif|webp|avif|bmp|tiff?|svg|heic|heif|jxl)([?#]|$)/i;
    const abs = (u) => {
      try {
        return new URL(u, document.baseURI).href;
      } catch {
        return null;
      }
    };
    // srcset candidates ("url 800w, url 2x"); image CDN URLs may hold commas.
    const candidates = (s) => {
      const res = [];
      let i = 0;
      s = s || "";
      while (i < s.length) {
        while (i < s.length && /[\s,]/.test(s[i])) i++;
        let j = i;
        while (j < s.length && !/\s/.test(s[j])) j++;
        let url = s.slice(i, j);
        let desc = "";
        i = j;
        if (url.endsWith(",")) url = url.replace(/,+$/, "");
        else {
          let k = s.indexOf(",", i);
          if (k < 0) k = s.length;
          desc = s.slice(i, k).trim();
          i = k + 1;
        }
        if (url) res.push([url, parseFloat(desc) || 1, /w$/i.test(desc)]);
      }
      return res;
    };
    const best = (img) => {
      const natural = img.naturalWidth || 1;
      let pick = /^https?:/i.test(img.currentSrc || img.src) ? img.currentSrc || img.src : null;
      let score = pick ? natural : 0;
      const sets = [img.getAttribute("srcset"), img.getAttribute("data-srcset")];
      if (img.parentElement?.tagName === "PICTURE") {
        for (const s of img.parentElement.querySelectorAll("source")) sets.push(s.getAttribute("srcset"), s.getAttribute("data-srcset"));
      }
      for (const set of sets) {
        for (const [u, n, isW] of candidates(set)) {
          const v = isW ? n : n * natural;
          const a = abs(u);
          if (a && /^https?:/i.test(a) && v > score) [pick, score] = [a, v];
        }
      }
      // Lazy loaders keep the real address in data-* until the picture scrolls into view.
      if (!pick) pick = abs(img.getAttribute("data-src") || img.getAttribute("data-original") || img.getAttribute("data-lazy-src") || "");
      return pick;
    };
    for (const root of roots) {
      for (const img of root.querySelectorAll("img")) {
        if (img.complete && img.naturalWidth && Math.max(img.naturalWidth, img.naturalHeight) < 64) continue;
        add(best(img), img.alt, "link", true);
      }
      for (const a of root.querySelectorAll("a[href]")) {
        try {
          if (IMAGE_EXT.test(new URL(a.href).pathname)) add(a.href, a.textContent || a.querySelector("img")?.alt, "link", true);
        } catch {
          /* not a URL */
        }
      }
    }
    for (const m of document.querySelectorAll('meta[property="og:image"], meta[name="twitter:image"]')) add(abs(m.content), "", "link", true);
    return [...out.values()];
  }
  for (const root of roots) {
    for (const a of root.querySelectorAll("a[href], area[href]")) {
      if (inSel(a)) add(a.href, a.textContent || a.getAttribute("title") || a.getAttribute("alt"), "link");
    }
    if (selectionOnly) continue;
    for (const m of root.querySelectorAll("video[src], audio[src], source[src], embed[src], object[data]")) {
      add(m.src || m.data, "", "media");
    }
  }
  if (!selectionOnly) {
    // URLs written as plain text (a list in a <pre>, a forum post). Cut-off ones ("…") are skipped.
    const re = /\bhttps?:\/\/[^\s<>"'`]+|\bwww\.[^\s<>"'`]+/gi;
    const skip = new Set(["SCRIPT", "STYLE", "NOSCRIPT", "A", "TEXTAREA"]);
    const scan = (text) => {
      for (const m of text.matchAll(re)) {
        let u = m[0];
        if (u.includes("...") || u.includes("…")) continue;
        u = u.replace(/[<>.,;:!?)\]}'"_-]+$/, "");
        if (/^www\./i.test(u)) u = "https://" + u;
        add(u, "", "text");
      }
    };
    const rejectInside = (n) => {
      for (let p = n.parentElement; p; p = p.parentElement) if (skip.has(p.tagName)) return NodeFilter.FILTER_REJECT;
      return NodeFilter.FILTER_ACCEPT;
    };
    for (const root of roots) {
      const walker = document.createTreeWalker(root, NodeFilter.SHOW_TEXT, { acceptNode: rejectInside });
      let budget = 200000;
      for (let n = walker.nextNode(); n && budget-- > 0; n = walker.nextNode()) {
        if (n.nodeValue && /https?:|www\./i.test(n.nodeValue)) scan(n.nodeValue);
      }
    }
    for (const t of document.querySelectorAll("textarea")) scan(t.value || "");
  }
  return [...out.values()];
}

function originOf(url) {
  try {
    const u = new URL(url);
    return `${u.protocol}//${u.host}`.toLowerCase();
  } catch {
    return null;
  }
}

/**
 * "Download all links…": collect the page's links and open them in SDM's Link Grabber,
 * where the user picks what to add. Nothing is added from here.
 */
async function grabLinks(tabId, pageUrl, selectionOnly, title, imagesOnly = false) {
  let results;
  try {
    results = await api.scripting.executeScript({ target: { tabId, allFrames: true }, func: collectLinks, args: [selectionOnly, imagesOnly] });
  } catch (e) {
    return { ok: false, error: e.message };
  }
  const seen = new Set();
  const links = [];
  for (const r of results || []) {
    for (const l of r?.result || []) {
      if (seen.has(l.url) || links.length >= 5000) continue;
      seen.add(l.url);
      l.name = nameHint(l.url, l.text);
      links.push(l);
    }
  }
  if (!links.length) return { ok: false, error: imagesOnly ? "no images found on this page" : "no links found on this page" };
  const cookies = {};
  for (const o of new Set(links.map((l) => originOf(l.url)).filter(Boolean))) {
    const c = await cookieString(o + "/");
    if (c) cookies[o] = c;
  }
  try {
    const r = await send({ type: "grab", page: pageUrl, title: title || null, source: "browser", links, cookies, user_agent: navigator.userAgent }, 20000);
    return r.ok ? { ok: true, links: r.links } : { ok: false, error: r.error || "SDM refused the list" };
  } catch (e) {
    return { ok: false, error: e.message };
  }
}

api.contextMenus.onClicked.addListener(async (info, tab) => {
  const page = info.pageUrl || tab?.url || null;
  if (info.menuItemId === "sdm-link") await sendOne(info.linkUrl, page);
  else if (info.menuItemId === "sdm-media") await sendOne(info.srcUrl, page);
  else if (info.menuItemId === "sdm-selection" && tab?.id != null) await grabLinks(tab.id, page, true, tab.title);
  else if (info.menuItemId === "sdm-page" && tab?.id != null) await grabLinks(tab.id, page, false, tab.title);
  else if (info.menuItemId === "sdm-images" && tab?.id != null) await grabLinks(tab.id, page, false, tab.title, true);
});

// ------------------------------------------------------------------ messages from popup / content script

api.runtime.onMessage.addListener((msg, sender, sendResponse) => {
  (async () => {
    // The page's download button needs neither the on/off switch nor SDM's capture
    // settings: it must not wait (up to 3 s) for them to load.
    if (!String(msg?.type || "").startsWith("overlay")) await ready;
    switch (msg?.type) {
      case "bypass":
        bypass.set(msg.url, Date.now() + 15000);
        return { ok: true };
      case "status": {
        try {
          const r = await send({ type: "ping" }, 4000);
          return { ok: true, version: r.version, service: r.service, enabled: state.enabled };
        } catch (e) {
          return { ok: false, error: e.message, enabled: state.enabled };
        }
      }
      case "setEnabled":
        state.enabled = !!msg.enabled;
        await api.storage.local.set({ enabled: state.enabled });
        return { ok: true };
      case "show":
        try { await send({ type: "show" }); return { ok: true }; } catch (e) { return { ok: false, error: e.message }; }
      case "streams": {
        const [tab] = await api.tabs.query({ active: true, currentWindow: true });
        const list = [...(streams.get(tab?.id)?.values() || [])].map((s) => ({ url: s.url, kind: s.kind }));
        const pageBlocked = mediaBlocked(tab?.url);
        return { ok: true, streams: list, pageUrl: tab?.url, pageBlocked };
      }
      case "downloadStream": {
        const [tab] = await api.tabs.query({ active: true, currentWindow: true });
        const s = streams.get(tab?.id)?.get(msg.url);
        if (!s) return { ok: false, error: "stream no longer available; reload the page" };
        try {
          return await send({
            type: "download",
            // SDM downloads HLS and DASH itself (DRM-protected streams are refused).
            kind: s.kind === "dash" ? "dash" : "hls",
            url: s.url,
            filename: (tab.title || "").slice(0, 120) || null,
            referrer: tab.url,
            cookies: pickHeader(s.info, "cookie") || (await cookieString(s.url)) || null,
            userAgent: pickHeader(s.info, "user-agent") || navigator.userAgent,
            headers: forwardHeaders(s.info),
          });
        } catch (e) {
          return { ok: false, error: e.message };
        }
      }
      // ---- from the in-page video overlay (sender.tab is the page's tab)
      case "overlayStreams": {
        const tabId = sender.tab?.id;
        const list = [...(streams.get(tabId)?.values() || [])].map((s) => ({ url: s.url, kind: s.kind }));
        const pageBlocked = mediaBlocked(sender.url) || mediaBlocked(sender.tab?.url);
        return { ok: true, streams: list, pageBlocked };
      }
      // The qualities a video page or a stream offers (from the page's player on YouTube,
      // else SDM with the page's cookies, so signed-in pages list what the user can see).
      case "overlayQualities":
        return overlayQualities(msg, sender);
      // The button listed a YouTube video's qualities from the page itself: have SDM
      // read the video meanwhile, so the download starts at once when one is picked.
      case "overlayWarm": {
        const url = String(msg.url || "");
        if (msg.kind !== "media" || !/^https?:/i.test(url) || mediaBlocked(url)) return { ok: false };
        sdmQualities("media", url, sender, true).catch(() => {});
        return { ok: true };
      }
      case "overlayDownload": {
        const url = String(msg.url || "");
        if (!/^https?:/i.test(url)) return { ok: false, error: "This video has no downloadable address" };
        if (mediaBlocked(url)) return { ok: false, error: "Not available for this site" };
        const kind = ["hls", "dash", "media"].includes(msg.kind) ? msg.kind : null;
        const title = String(msg.title || "").trim().slice(0, 120);
        const quality = typeof msg.quality === "string" && /^[a-z0-9-]{1,20}$/i.test(msg.quality) ? msg.quality : null;
        try {
          return await send({
            type: "download",
            kind,
            url,
            quality,
            // Direct files keep the server's name; streams are named after the page.
            filename: (kind === "hls" || kind === "dash") && title ? title : null,
            ...(await overlaySession(url, sender)),
          });
        } catch (e) {
          return { ok: false, error: e.message };
        }
      }
      case "downloadPage": {
        const [tab] = await api.tabs.query({ active: true, currentWindow: true });
        if (!tab?.url || !/^https?:/i.test(tab.url)) return { ok: false, error: "not a web page" };
        if (mediaBlocked(tab.url)) {
          return { ok: false, error: "For this site, copy the link and use Add URL → \"video page\" in the SDM app." };
        }
        try {
          return await send({ type: "download", kind: "media", url: tab.url, referrer: tab.url, userAgent: navigator.userAgent, headers: [] });
        } catch (e) {
          return { ok: false, error: e.message };
        }
      }
      case "grabPage": {
        const [tab] = await api.tabs.query({ active: true, currentWindow: true });
        if (!tab?.id) return { ok: false, error: "no active tab" };
        return grabLinks(tab.id, tab.url, false, tab.title, !!msg.images);
      }
      default:
        return { ok: false, error: "unknown message" };
    }
  })().then(sendResponse);
  return true;
});

// ------------------------------------------------------------------ keyboard shortcut

/**
 * "Open the download menu" (manifest "commands", Alt+Shift+D by default): the frame of the
 * active tab with the video playing (else the largest one) opens its button's menu.
 */
api.commands?.onCommand.addListener(async (command) => {
  if (command !== "media-menu") return;
  const [tab] = await api.tabs.query({ active: true, currentWindow: true });
  if (!tab?.id || mediaBlocked(tab.url)) return;
  let best = null;
  try {
    const found = await api.scripting.executeScript({ target: { tabId: tab.id, allFrames: true }, func: frameMedia });
    for (const r of found || []) {
      const v = r.result;
      if (v && (!best || v.playing > best.playing || (v.playing === best.playing && v.area > best.area))) best = { ...v, frameId: r.frameId };
    }
  } catch {
    /* a page the extension can't script */
  }
  if (!best) return;
  api.tabs.sendMessage(tab.id, { type: "openMediaMenu" }, { frameId: best.frameId }).catch?.(() => {});
});

/** Runs in each frame: how big the video or audio there is, and whether it plays. */
function frameMedia() {
  let best = null;
  for (const el of document.querySelectorAll("video, audio")) {
    const r = el.getBoundingClientRect();
    if (r.width < 160 || r.height < 24 || r.bottom <= 0 || r.top >= innerHeight) continue;
    const v = { area: Math.round(r.width * r.height), playing: el.paused ? 0 : 1 };
    if (!best || v.playing > best.playing || (v.playing === best.playing && v.area > best.area)) best = v;
  }
  return best;
}

// ------------------------------------------------------------------ lifecycle

api.tabs.onRemoved.addListener((tabId) => streams.delete(tabId));
api.tabs.onUpdated.addListener((tabId, change) => {
  if (change.status === "loading" && change.url) {
    streams.delete(tabId);
    (api.action ?? api.browserAction)?.setBadgeText({ tabId, text: "" });
  }
});

api.runtime.onInstalled.addListener(() => {
  setupMenus();
  refreshConfig();
});
api.runtime.onStartup?.addListener(() => refreshConfig());

// `ready` (above) loads the saved state; then refresh it from SDM.
ready.then(() => refreshConfigSoon());
setInterval(refreshConfig, 5 * 60 * 1000);
