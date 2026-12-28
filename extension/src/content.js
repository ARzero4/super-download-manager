// Super Download Manager — content script.
//  1. Alt+click a link to let the browser download it itself (bypass SDM capture).
//  2. IDM-style overlay: hovering a video, an audio player or a large image shows a
//     "Download" button (see "media overlay" below).
(() => {
  const api = globalThis.browser ?? globalThis.chrome;
  if (globalThis.__sdmContentLoaded) return;
  globalThis.__sdmContentLoaded = true;

  // ---------------------------------------------------------------- Alt+click bypass
  document.addEventListener(
    "click",
    (e) => {
      if (!e.altKey) return;
      const a = e.target instanceof Element ? e.target.closest("a[href]") : null;
      if (a && /^https?:/i.test(a.href)) {
        api.runtime.sendMessage({ type: "bypass", url: a.href }).catch?.(() => {});
      }
    },
    true,
  );

  // ---------------------------------------------------------------- media overlay
  // IDM-style buttons. Hovering a video, an audio player or a large image shows a
  // "Download" button, always the same size. Clicking it opens a menu: a video lists the
  // qualities SDM finds for it (yt-dlp for the page, or the stream's own variants) and its
  // other sources; an image lists the sizes the page offers and the full-size file.
  // Store builds (`node build.mjs` makes dist/store-*) leave YouTube out (store policy);
  // the sideloaded build hands YouTube pages to the desktop app's yt-dlp like any site.
  const STORE_BUILD = false;
  if (STORE_BUILD && /(^|\.)(youtube\.com|youtube-nocookie\.com)$/i.test(location.hostname)) return;

  /** Smallest size on screen (CSS px) that gets a button. */
  const MIN = { video: [220, 124], audio: [160, 24], image: [120, 90] };
  /** Pictures smaller than this (their own pixels) are icons, avatars and emoji. */
  const IMAGE_MIN_PIXELS = 200;
  /** An image this deep in the stack at the pointer is a backdrop under other content. */
  const IMAGE_MAX_DEPTH = 4;
  const HIDE_DELAY = 1400;
  /** The pointer rests on a video this long: start finding its qualities before the click. */
  const PREFETCH_DELAY = 400;
  const IMAGE_EXT = /\.(jpe?g|png|gif|webp|avif|bmp|tiff?|svg|heic|heif|jxl)([?#]|$)/i;
  const site = location.hostname.toLowerCase();
  const prefs = { video: true, image: true, off: false, pos: "tr" };
  const PREF_DEFAULTS = { overlay: true, overlayImages: true, overlayOffSites: [], overlayPos: "tr" };
  /** Corners the button can sit in (popup "Button position"): top/bottom + right/left. */
  const POSITIONS = ["tr", "tl", "br", "bl"];

  function applyPrefs(v) {
    prefs.video = v.overlay !== false;
    prefs.image = v.overlayImages !== false;
    prefs.off = Array.isArray(v.overlayOffSites) && v.overlayOffSites.includes(site);
    prefs.pos = POSITIONS.includes(v.overlayPos) ? v.overlayPos : "tr";
    if (wrap) wrap.classList.toggle("up", prefs.pos[0] === "b");
    if (current) place();
    if (current && !wanted(current)) hide(true);
  }
  function loadPrefs() {
    try {
      api.storage?.local.get(PREF_DEFAULTS).then(applyPrefs, () => {});
    } catch {
      /* storage unavailable in some frames */
    }
  }
  loadPrefs();
  try {
    api.storage?.onChanged?.addListener((ch) => {
      if (ch.overlay || ch.overlayImages || ch.overlayOffSites || ch.overlayPos) loadPrefs();
    });
  } catch {
    /* storage unavailable in some frames */
  }

  const CSS = `
    :host { all: initial; }
    * { box-sizing: border-box; font-family: "Segoe UI", system-ui, -apple-system, sans-serif; }
    .wrap { position: fixed; top: 0; left: 0; display: flex; flex-direction: column; align-items: flex-end; gap: 6px;
            pointer-events: auto; transition: opacity .15s ease; }
    /* Bottom corners: the menu opens upwards; left corners: everything lines up left. */
    .wrap.up { flex-direction: column-reverse; }
    .wrap.left { align-items: flex-start; }
    /* One fixed size for every kind of element and every label ("Download", "Sending…"). */
    .btn { display: flex; align-items: center; justify-content: center; gap: 7px; width: 136px; min-width: 136px;
           max-width: 136px; height: 34px; padding: 0 12px; margin: 0; border: 0; border-radius: 17px; background: #1f6fd1;
           color: #fff; font-size: 14px; font-weight: 600; cursor: pointer; box-shadow: 0 2px 10px rgba(0,0,0,.35);
           line-height: 1; white-space: nowrap; flex: none; }
    .btn:hover { background: #185bb0; }
    .btn:focus-visible { outline: 3px solid #9cc3ff; outline-offset: 2px; }
    .btn svg { width: 16px; height: 16px; flex: none; }
    .btn .label { overflow: hidden; text-overflow: ellipsis; }
    .btn.ok { background: #1a7f37; } .btn.err { background: #c42b1c; }
    .note { max-width: 300px; padding: 7px 10px; border-radius: 8px; background: #c42b1c; color: #fff; font-size: 13px;
            line-height: 1.35; box-shadow: 0 4px 14px rgba(0,0,0,.3); }
    .note[hidden] { display: none; }
    .menu { min-width: 300px; max-width: 420px; max-height: min(70vh, 480px); overflow-y: auto; padding: 6px;
            border-radius: 10px; background: #ffffff; color: #1b1b1b; box-shadow: 0 8px 28px rgba(0,0,0,.35);
            border: 1px solid rgba(0,0,0,.12); }
    .menu[hidden] { display: none; }
    .item { display: block; width: 100%; text-align: left; border: 0; background: transparent; color: inherit;
            padding: 9px 12px; border-radius: 7px; cursor: pointer; }
    .item:hover, .item:focus-visible { background: rgba(31,111,209,.12); outline: none; }
    .item b { display: block; font-size: 15px; font-weight: 600; }
    .item span { display: block; font-size: 13px; opacity: .7; margin-top: 2px; overflow: hidden; text-overflow: ellipsis; white-space: nowrap; }
    .item.quiet { margin-top: 4px; padding: 7px 12px; font-size: 13px; opacity: .75; border-top: 1px solid rgba(127,127,127,.25); border-radius: 0 0 7px 7px; }
    .empty { padding: 10px 12px; font-size: 14px; opacity: .75; }
    .head { padding: 8px 12px 3px; font-size: 12px; font-weight: 600; letter-spacing: .02em; opacity: .65;
            overflow: hidden; text-overflow: ellipsis; white-space: nowrap; }
    .head:not(:first-child) { margin-top: 4px; border-top: 1px solid rgba(127,127,127,.25); padding-top: 9px; }
    .item.q { display: flex; align-items: baseline; gap: 12px; padding: 8px 12px; }
    .item.q b { flex: none; min-width: 78px; }
    .item.q span { flex: 1; margin-top: 0; }
    .busy { padding: 6px 12px 8px; font-size: 13px; opacity: .65; }
    @media (prefers-color-scheme: dark) {
      .menu { background: #2b2b2b; color: #f3f3f3; border-color: rgba(255,255,255,.12); }
      .item:hover, .item:focus-visible { background: rgba(96,165,250,.18); }
    }
  `;
  const ICON =
    '<svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2.4" stroke-linecap="round" stroke-linejoin="round"><path d="M12 4v11"/><path d="m6.5 10 5.5 5.5 5.5-5.5"/><path d="M5 20h14"/></svg>';

  let host = null;
  let wrap, btn, label, note, menu;
  let menuSeq = 0; // bumped whenever the menu is rebuilt or closed: late answers are dropped
  let current = null; // the element the button is attached to
  let currentBox = null; // what it is placed on: the element, or its player when that covers it
  let currentLink = null; // a link over or around it (a thumbnail's page)
  let hideTimer = 0;
  let prefetchTimer = 0;
  let resetTimer = 0;
  let rafPending = false;
  let lastPoint = null;

  function ensureUi() {
    if (host) return;
    host = document.createElement("sdm-video-overlay");
    host.setAttribute("style", "all: initial !important; position: fixed !important; z-index: 2147483647 !important; top: 0 !important; left: 0 !important; width: 0 !important; height: 0 !important;");
    const root = host.attachShadow({ mode: "closed" });
    const style = document.createElement("style");
    style.textContent = CSS;
    wrap = document.createElement("div");
    wrap.className = "wrap";
    wrap.style.display = "none";
    btn = document.createElement("button");
    btn.className = "btn";
    btn.type = "button";
    btn.title = "Download with Super Download Manager";
    btn.insertAdjacentHTML("afterbegin", ICON); // static markup, no page data
    label = document.createElement("span");
    label.className = "label";
    label.textContent = "Download";
    btn.append(label);
    btn.setAttribute("aria-haspopup", "menu");
    note = document.createElement("div");
    note.className = "note";
    note.setAttribute("role", "status");
    note.hidden = true;
    menu = document.createElement("div");
    menu.className = "menu";
    menu.setAttribute("role", "menu");
    menu.hidden = true;
    wrap.append(btn, note, menu);
    wrap.classList.toggle("up", prefs.pos[0] === "b");
    // Arrow keys move through the menu; Escape closes it (see the keydown handler below).
    menu.addEventListener("keydown", (e) => {
      if (e.key !== "ArrowDown" && e.key !== "ArrowUp") return;
      const items = [...menu.querySelectorAll(".item")];
      if (!items.length) return;
      e.preventDefault();
      e.stopPropagation();
      const i = items.indexOf(menu.getRootNode().activeElement);
      const next = e.key === "ArrowDown" ? (i + 1) % items.length : (i <= 0 ? items.length - 1 : i - 1);
      items[next].focus();
    });
    root.append(style, wrap);
    mount();
    btn.addEventListener("click", (e) => {
      e.preventDefault();
      e.stopPropagation();
      if (!menu.hidden) closeMenu();
      else onButton();
    });
    wrap.addEventListener("mouseenter", () => clearTimeout(hideTimer));
    wrap.addEventListener("mouseleave", scheduleHide);
    // Keep clicks inside the overlay from reaching the page/player.
    for (const t of ["mousedown", "mouseup", "pointerdown", "pointerup", "dblclick"]) {
      wrap.addEventListener(t, (e) => e.stopPropagation());
    }
  }

  function mount() {
    if (!host) return;
    // In fullscreen only the fullscreen element's subtree is rendered.
    const fs = document.fullscreenElement;
    const parent = fs && !(fs instanceof HTMLVideoElement) ? fs : document.documentElement;
    if (host.parentNode !== parent) parent.appendChild(host);
  }
  document.addEventListener("fullscreenchange", () => {
    mount();
    if (document.fullscreenElement instanceof HTMLVideoElement) hide(true);
  });

  function kindOf(el) {
    if (el instanceof HTMLVideoElement) return "video";
    if (el instanceof HTMLAudioElement) return "audio";
    if (el instanceof HTMLImageElement) return "image";
    return null;
  }

  function wanted(el) {
    if (prefs.off) return false;
    return kindOf(el) === "image" ? prefs.image : prefs.video;
  }

  /** `srcset` candidates as [url, descriptor]; URLs may hold commas (image CDNs do). */
  function parseSrcset(s) {
    const out = [];
    let i = 0;
    s = s || "";
    while (i < s.length) {
      while (i < s.length && /[\s,]/.test(s[i])) i++;
      let j = i;
      while (j < s.length && !/\s/.test(s[j])) j++;
      let url = s.slice(i, j);
      let desc = "";
      i = j;
      if (url.endsWith(",")) {
        url = url.replace(/,+$/, "");
      } else {
        let k = s.indexOf(",", i);
        if (k < 0) k = s.length;
        desc = s.slice(i, k).trim();
        i = k + 1;
      }
      if (url) out.push([url, desc]);
    }
    return out;
  }

  /** The largest version of a picture the page offers (srcset, <picture> sources). */
  function bestImage(img) {
    const natural = img.naturalWidth || 1;
    let best = img.currentSrc || img.src || "";
    let score = /^https?:/i.test(best) ? natural : 0;
    const sets = [img.getAttribute("srcset")];
    if (img.parentElement instanceof HTMLPictureElement) {
      for (const s of img.parentElement.querySelectorAll("source[srcset]")) sets.push(s.getAttribute("srcset"));
    }
    for (const set of sets) {
      for (const [u, d] of parseSrcset(set)) {
        let abs;
        try {
          abs = new URL(u, document.baseURI).href;
        } catch {
          continue;
        }
        if (!/^https?:/i.test(abs)) continue;
        const n = parseFloat(d) || 1;
        const v = /w$/i.test(d) ? n : n * natural;
        if (v > score) {
          score = v;
          best = abs;
        }
      }
    }
    return /^https?:/i.test(best) ? best : "";
  }

  function usable(el, box = el) {
    const k = kindOf(el);
    if (!k || !wanted(el)) return false;
    const r = box.getBoundingClientRect();
    const [w, h] = MIN[k];
    if (r.width < w || r.height < h) return false;
    if (k === "image" && (Math.max(el.naturalWidth, el.naturalHeight) < IMAGE_MIN_PIXELS || !imageOptions(el).length)) return false;
    return getComputedStyle(box).visibility !== "hidden";
  }

  /**
   * The video of a player box under the pointer whose own video is covered or not drawn
   * yet (YouTube before playing shows a thumbnail and a play button over it). Only a box
   * holding exactly one video, a few levels up from it, about its size (an article with
   * one video in it is not its player), and smaller than the window.
   */
  function playerVideo(el) {
    if (!(el instanceof HTMLElement) || el === document.body || el === document.documentElement) return null;
    const vids = el.getElementsByTagName("video");
    if (vids.length !== 1) return null;
    const v = vids[0];
    const r = el.getBoundingClientRect();
    const area = r.width * r.height;
    if (area > innerWidth * innerHeight * 0.9) return null;
    const vr = v.getBoundingClientRect();
    const varea = vr.width * vr.height;
    if (varea > 0 && varea < area * 0.5) return null;
    let depth = 0;
    for (let p = v.parentElement; p && p !== el; p = p.parentElement) if (++depth > 6) return null;
    return v;
  }

  function place() {
    if (!current || !wrap) return;
    const r = (currentBox || current).getBoundingClientRect();
    if (r.bottom < 0 || r.top > innerHeight || r.width < 40) {
      hide(true);
      return;
    }
    const kind = kindOf(current);
    const bh = btn.offsetHeight || 34;
    const ww = wrap.offsetWidth || 140;
    const wh = wrap.offsetHeight || bh;
    const inset = kind === "audio" ? 0 : 10;
    // The corner from the popup's "Button position". The overlay is anchored by that
    // corner, so opening the (wider, taller) menu grows it into the element, not off it.
    const left = prefs.pos[1] === "l";
    const bottom = prefs.pos[0] === "b" && kind !== "audio";
    wrap.classList.toggle("left", left);
    wrap.classList.toggle("up", bottom);
    const x = left ? Math.min(innerWidth - ww - 4, Math.max(4, r.left + inset)) : Math.max(4, Math.min(innerWidth - 4, r.right - inset) - ww);
    let y;
    if (kind === "audio") {
      // Above the player (its controls fill it), or under it at the top of the window.
      y = r.top - bh - 6 >= 4 ? r.top - bh - 6 : r.bottom + 6;
    } else if (bottom) {
      // The button's bottom on the element's bottom edge; the menu above it.
      y = Math.max(4, Math.min(innerHeight - 4, r.bottom - inset) - wh);
    } else {
      y = Math.max(4, r.top + inset);
      if (y + bh > r.bottom - 4 && r.bottom - bh - 4 >= 4) y = r.bottom - bh - 4;
    }
    wrap.style.transform = `translate(${Math.round(x)}px, ${Math.round(y)}px)`;
  }

  function show(el, link, box = el) {
    ensureUi();
    clearTimeout(hideTimer);
    currentBox = box;
    if (current !== el) {
      current = el;
      closeMenu();
      btn.title = kindOf(el) === "image" ? "Download this image with Super Download Manager" : "Download with Super Download Manager";
      clearTimeout(prefetchTimer);
      if (kindOf(el) !== "image") prefetchTimer = setTimeout(() => prefetch(el), PREFETCH_DELAY);
    }
    currentLink = link;
    mount();
    wrap.style.display = "flex";
    place();
  }

  function hide(now) {
    clearTimeout(hideTimer);
    if (!wrap) return;
    if (now) {
      clearTimeout(prefetchTimer);
      wrap.style.display = "none";
      closeMenu();
      current = null;
      currentBox = null;
      currentLink = null;
    } else {
      scheduleHide();
    }
  }

  function scheduleHide() {
    clearTimeout(hideTimer);
    hideTimer = setTimeout(() => {
      if (menu && !menu.hidden) return; // keep open while the menu is showing
      hide(true);
    }, HIDE_DELAY);
  }

  const KEEP = Symbol("keep");

  /** The media element under the pointer and a link over or around it; KEEP over our button. */
  function mediaAt(x, y) {
    let link = null;
    let player = null; // a player box over a covered video, if no media element is hit
    const stack = document.elementsFromPoint(x, y);
    for (let i = 0; i < stack.length; i++) {
      const el = stack[i];
      if (el === host) return KEEP;
      const k = kindOf(el);
      if (!k) {
        if (!link && el instanceof HTMLAnchorElement && /^https?:/i.test(el.href)) link = el.href;
        if (!player && i < 8) {
          const v = playerVideo(el);
          if (v) player = { el: v, box: el };
        }
        continue;
      }
      if (k === "image" && i >= IMAGE_MAX_DEPTH) break;
      if (!usable(el)) break;
      const around = el.closest("a[href]");
      return { el, box: el, link: around && /^https?:/i.test(around.href) ? around.href : link };
    }
    if (player && usable(player.el, player.box)) {
      const around = player.el.closest("a[href]");
      return { ...player, link: around && /^https?:/i.test(around.href) ? around.href : link };
    }
    return null;
  }

  document.addEventListener(
    "mousemove",
    (e) => {
      if (prefs.off || (!prefs.video && !prefs.image)) return;
      lastPoint = [e.clientX, e.clientY];
      if (rafPending) return;
      rafPending = true;
      requestAnimationFrame(() => {
        rafPending = false;
        if (!lastPoint) return;
        const hit = mediaAt(lastPoint[0], lastPoint[1]);
        if (hit === KEEP) clearTimeout(hideTimer);
        else if (hit) show(hit.el, hit.link, hit.box);
        else if (current) scheduleHide();
      });
    },
    { capture: true, passive: true },
  );
  addEventListener("scroll", () => place(), { capture: true, passive: true });
  addEventListener("resize", () => place(), { passive: true });
  document.addEventListener("keydown", (e) => {
    if (e.key === "Escape" && menu && !menu.hidden) closeMenu();
  });
  document.addEventListener("click", (e) => {
    if (menu && !menu.hidden && !e.composedPath().includes(host)) closeMenu();
  });

  function closeMenu() {
    if (!menu) return;
    menuSeq++;
    menu.hidden = true;
  }

  // ---------------------------------------------------------------- what the button offers

  function shortName(u) {
    try {
      const p = new URL(u).pathname.split("/").filter(Boolean);
      return decodeURIComponent(p.slice(-2).join("/")) || new URL(u).hostname;
    } catch {
      return u;
    }
  }

  function samePage(u) {
    return u.split("#")[0] === location.href.split("#")[0];
  }

  /** Every size of a picture the page offers (shown, srcset, <picture> sources), largest first. */
  function imageSizes(img) {
    const natural = img.naturalWidth || 0;
    const seen = new Map();
    const add = (u, score, label) => {
      let abs;
      try {
        abs = new URL(u, document.baseURI).href;
      } catch {
        return;
      }
      if (!/^https?:/i.test(abs)) return;
      const had = seen.get(abs);
      if (!had || (had.score < score && !had.exact)) seen.set(abs, { url: abs, score, label, exact: false });
    };
    const sets = [img.getAttribute("srcset")];
    if (img.parentElement instanceof HTMLPictureElement) {
      for (const s of img.parentElement.querySelectorAll("source[srcset]")) sets.push(s.getAttribute("srcset"));
    }
    for (const set of sets) {
      for (const [u, d] of parseSrcset(set)) {
        const n = parseFloat(d) || 1;
        if (/w$/i.test(d)) add(u, n, `${Math.round(n)} px wide`);
        else add(u, n * (natural || 1), natural ? `${Math.round(n * natural)} px wide` : `${n}×`);
      }
    }
    const shown = img.currentSrc || img.src || "";
    if (/^https?:/i.test(shown)) {
      // The picture on screen: its real size is known.
      seen.set(shown, { url: shown, score: natural || 1, label: natural ? `${natural} × ${img.naturalHeight}` : "This image", exact: true });
    }
    return [...seen.values()].sort((a, b) => b.score - a.score);
  }

  function imageOptions(img) {
    const out = [];
    const a = img.closest("a[href]");
    const full = a && /^https?:/i.test(a.href) && IMAGE_EXT.test(new URL(a.href).pathname) ? a.href : null;
    const sizes = imageSizes(img).filter((s) => s.url !== full);
    if (full) out.push({ title: "Full size", detail: `Linked file · ${shortName(full)}`, kind: null, url: full });
    sizes.slice(0, full ? 4 : 5).forEach((s, i) => {
      out.push({ title: s.label, detail: (i === 0 && !full && sizes.length > 1 ? "Largest · " : "") + shortName(s.url), kind: null, url: s.url });
    });
    return out;
  }

  async function mediaOptions(el, link) {
    const kind = kindOf(el);
    const what = kind === "audio" ? "audio" : "video";
    const out = [];
    const src = el.currentSrc || el.src || el.querySelector("source[src]")?.src || "";
    if (/^https?:/i.test(src)) out.push({ title: `Download this ${what}`, detail: `File · ${shortName(src)}`, kind: "http", url: src });
    const r = await ask({ type: "overlayStreams" });
    for (const s of r.streams || []) {
      const dash = s.kind === "dash";
      out.push({ title: dash ? "Stream (DASH)" : "Stream (HLS)", detail: shortName(s.url), kind: dash ? "dash" : "hls", url: s.url });
    }
    if (!r.pageBlocked) {
      // A thumbnail's preview plays the page it links to; otherwise it's this page's video.
      if (link && !samePage(link)) {
        out.push({ title: `The linked ${what}`, detail: shortName(link), kind: "media", url: link });
      } else if (/^https?:/i.test(location.href)) {
        out.push({ title: `This page's ${what}`, detail: location.hostname, kind: "media", url: location.href });
      }
    }
    return out;
  }

  /** A short word on the button (its size never changes); a longer message goes under it. */
  function flash(text, cls, message = "") {
    clearTimeout(resetTimer);
    label.textContent = text;
    btn.title = message || text;
    btn.classList.remove("ok", "err");
    if (cls) btn.classList.add(cls);
    note.textContent = message.length > 160 ? `${message.slice(0, 158)}…` : message;
    note.hidden = !message;
    place();
    resetTimer = setTimeout(
      () => {
        label.textContent = "Download";
        btn.title = "Download with Super Download Manager";
        btn.classList.remove("ok", "err");
        note.hidden = true;
        place();
      },
      message ? 5000 : 2600,
    );
  }

  async function ask(msg) {
    try {
      return (await api.runtime.sendMessage(msg)) || { ok: false };
    } catch (e) {
      return { ok: false, error: e?.message || "extension unavailable" };
    }
  }

  async function send(o, quality = null) {
    closeMenu();
    flash("Sending…");
    const res = await ask({ type: "overlayDownload", kind: o.kind, url: o.url, quality, title: document.title });
    if (res.ok) flash("Sent to SDM", "ok");
    else flash("Failed", "err", res.error || "SDM did not take the download");
  }

  async function hideOnThisSite() {
    closeMenu();
    try {
      const v = await api.storage.local.get({ overlayOffSites: [] });
      const list = Array.isArray(v.overlayOffSites) ? v.overlayOffSites : [];
      if (!list.includes(site)) await api.storage.local.set({ overlayOffSites: [...list, site] });
    } catch {
      /* storage unavailable */
    }
    prefs.off = true;
    hide(true);
  }

  /**
   * The keyboard shortcut (background "openMediaMenu"): the video or audio playing here,
   * else the largest one on screen. Its button shows and its menu opens.
   */
  function shortcutTarget() {
    const all = [...document.querySelectorAll("video, audio")].filter((el) => {
      const r = el.getBoundingClientRect();
      return r.bottom > 0 && r.top < innerHeight && r.right > 0 && r.left < innerWidth && usable(el);
    });
    const area = (el) => {
      const r = el.getBoundingClientRect();
      return r.width * r.height;
    };
    return all.find((el) => !el.paused) || all.sort((a, b) => area(b) - area(a))[0] || null;
  }

  try {
    api.runtime.onMessage.addListener((msg, _sender, reply) => {
      if (msg?.type === "mediaCandidate") {
        const el = shortcutTarget();
        reply(el ? { area: Math.round(el.getBoundingClientRect().width * el.getBoundingClientRect().height), playing: !el.paused } : null);
        return;
      }
      if (msg?.type !== "openMediaMenu" || prefs.off) return;
      const el = shortcutTarget();
      if (!el) return;
      const around = el.closest("a[href]");
      show(el, around && /^https?:/i.test(around.href) ? around.href : null);
      clearTimeout(hideTimer);
      onButton();
    });
  } catch {
    /* no messaging in this frame */
  }

  async function onButton() {
    const el = current;
    if (!el) return;
    note.hidden = true;
    if (kindOf(el) === "image") return showMenu(el, imageOptions(el), "Image sizes");
    const seq = ++menuSeq;
    menu.textContent = "";
    const loading = document.createElement("div");
    loading.className = "empty";
    loading.textContent = "Looking for sources…";
    menu.append(loading);
    menu.hidden = false;
    place();
    const options = await mediaOptions(el, currentLink);
    if (current !== el || seq !== menuSeq) return;
    showMenu(el, options);
  }

  function item(title, detail, onPick, cls = "item") {
    const b = document.createElement("button");
    b.type = "button";
    b.className = cls;
    b.setAttribute("role", "menuitem");
    const t = document.createElement("b");
    t.textContent = title;
    b.append(t);
    if (detail) {
      const d = document.createElement("span");
      d.textContent = detail;
      b.append(d);
    }
    b.addEventListener("click", (e) => {
      e.preventDefault();
      e.stopPropagation();
      onPick();
    });
    return b;
  }

  function heading(text) {
    const h = document.createElement("div");
    h.className = "head";
    h.textContent = text;
    h.title = text;
    return h;
  }

  /**
   * The menu. A video page (yt-dlp) or else the first stream is expanded into the
   * qualities SDM finds for it; "Best quality" can be picked while they load.
   */
  function showMenu(el, options, title = "") {
    const seq = ++menuSeq;
    menu.textContent = "";
    if (title) menu.append(heading(title));
    if (!options.length) {
      const empty = document.createElement("div");
      empty.className = "empty";
      empty.textContent = `No downloadable source found for this ${kindOf(el) || "video"}.`;
      menu.append(empty);
    }
    const expand = qualitySource(options);
    for (const o of options) {
      if (o === expand) {
        menu.append(heading(`${o.title} · ${o.detail}`));
        const group = document.createElement("div");
        group.className = "group";
        menu.append(group);
        listQualities(o, group, seq);
      } else if (kindOf(el) === "image") {
        menu.append(item(o.title, o.detail, () => send(o), "item q"));
      } else {
        menu.append(item(o.title, o.detail, () => send(o)));
      }
    }
    const off = item(`Hide these buttons on ${site}`, "", hideOnThisSite, "item quiet");
    off.title = "Turn them back on from the SDM toolbar button";
    menu.append(off);
    menu.hidden = false;
    place();
    menu.querySelector(".item")?.focus();
  }

  /** The source a video's menu expands into qualities: its page (yt-dlp), else a stream. */
  function qualitySource(options) {
    return options.find((o) => o.kind === "media") || options.find((o) => o.kind === "hls" || o.kind === "dash");
  }

  // ---- YouTube: ask the page itself (youtube_main.js runs in YouTube's own page)
  const yt = globalThis.sdmYouTube; // youtube.js, loaded just before this script
  const ON_YOUTUBE = /(^|\.)(youtube\.com|youtube-nocookie\.com)$/i.test(location.hostname);
  let ytAsked = 0;

  /** The page player's data for video `id`: null (not ready), undefined (nobody answered). */
  function askYouTubePage(id) {
    return new Promise((resolve) => {
      const n = ++ytAsked;
      const done = (v) => {
        removeEventListener("sdm:yt-answer", onAnswer);
        clearTimeout(timer);
        resolve(v);
      };
      const onAnswer = (e) => {
        let a;
        try {
          a = JSON.parse(String(e.detail));
        } catch {
          return;
        }
        if (a && a.n === n) done(a.data || null);
      };
      const timer = setTimeout(() => done(undefined), 300);
      addEventListener("sdm:yt-answer", onAnswer);
      dispatchEvent(new CustomEvent("sdm:yt-ask", { detail: JSON.stringify({ n, id }) }));
    });
  }

  /** A YouTube video's qualities from the page's player (IDM-fast), or null. */
  async function fromYouTubePage(o) {
    const id = yt && ON_YOUTUBE && o.kind === "media" ? yt.youtubeId(o.url) : "";
    if (!id) return null;
    // A player still loading has nothing yet: look again shortly.
    for (let attempt = 0; attempt < 4; attempt++) {
      if (attempt) await new Promise((r) => setTimeout(r, 400));
      const d = await askYouTubePage(id);
      if (d === undefined || d?.live) return null; // no page script (or a live stream): ask SDM
      const choices = yt.youtubeChoices(d);
      if (choices.length) return { ok: true, title: d.title || null, choices, from: "page" };
    }
    return null;
  }

  // Quality lookups by source, shared by the early lookup and the click.
  const lookups = new Map();
  function qualities(o, early = false) {
    const key = `${o.kind} ${o.url}`;
    let p = lookups.get(key);
    if (!p) {
      p = (async () => {
        const page = await fromYouTubePage(o);
        if (page) {
          // SDM reads the video meanwhile (the download then starts at once); early
          // (the pointer resting) only for the page's own video, not every preview.
          if (!early || samePage(o.url)) ask({ type: "overlayWarm", kind: o.kind, url: o.url });
          return page;
        }
        return ask({ type: "overlayQualities", kind: o.kind, url: o.url, prefetch: early });
      })();
      lookups.set(key, p);
      // Failures (and early lookups turned away as busy) are asked again next time.
      p.then((r) => {
        if (!r.ok) lookups.delete(key);
      });
      setTimeout(() => lookups.get(key) === p && lookups.delete(key), 10 * 60 * 1000);
    }
    return p;
  }

  async function prefetch(el) {
    if (current !== el || !menu.hidden) return;
    const o = qualitySource(await mediaOptions(el, currentLink));
    if (o && current === el) qualities(o, true);
  }

  async function listQualities(o, group, seq) {
    const best = item("Best quality", "Pick now, or wait for the list", () => send(o, "best"), "item q");
    const busy = document.createElement("div");
    busy.className = "busy";
    busy.textContent = "Finding qualities…";
    group.append(best, busy);
    let r = await qualities(o);
    // An early lookup turned away (too many at once) is asked for again now.
    if (!r.ok && r.error === "busy") r = await qualities(o);
    if (seq !== menuSeq) return;
    group.dataset.from = r.ok ? r.from || "sdm" : "error"; // where the list came from (tests read it)
    const choices = r.ok && Array.isArray(r.choices) ? r.choices.filter((c) => c && typeof c.key === "string") : [];
    group.textContent = "";
    if (r.ok && r.title) {
      const head = group.previousElementSibling;
      if (head?.classList.contains("head")) head.textContent = head.title = String(r.title);
    }
    if (!choices.length) {
      group.append(item("Best quality", r.ok ? "Only one quality offered" : `Could not list qualities: ${r.error || "unknown error"}`, () => send(o, "best"), "item q"));
    }
    for (const c of choices) group.append(item(String(c.label || c.key), String(c.detail || ""), () => send(o, c.key), "item q"));
    place();
    if (!menu.contains(menu.ownerDocument?.activeElement)) group.querySelector(".item")?.focus();
  }
})();
