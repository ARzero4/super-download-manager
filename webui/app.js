// Super Download Manager web UI: one page, no framework, no build step.
// Talks to the service with the same JSON-RPC calls as the desktop UI (POST rpc) and
// follows live progress through Server-Sent Events (GET events). All URLs are relative,
// so the page also works behind a reverse proxy under a sub-path.
'use strict';

(() => {
  const $ = (id) => document.getElementById(id);
  const downloads = new Map(); // id -> DownloadInfo shown in the list
  const rows = new Map(); // id -> row elements
  const pending = new Map(); // id -> DownloadInfo waiting for confirmation
  let rpcId = 0;
  let query = '';
  let events = null;
  let started = false;
  let toastTimer = 0;

  class SignedOut extends Error {}

  // ------------------------------------------------------------ server calls

  async function rpc(method, params) {
    const res = await fetch('rpc', {
      method: 'POST',
      credentials: 'same-origin',
      headers: { 'Content-Type': 'application/json' },
      body: JSON.stringify({ jsonrpc: '2.0', id: ++rpcId, method, params: params === undefined ? null : params }),
    });
    if (res.status === 401) {
      showLogin();
      throw new SignedOut('Signed out');
    }
    let body;
    try {
      body = await res.json();
    } catch {
      throw new Error(`The service answered HTTP ${res.status}`);
    }
    if (body.error) throw new Error(body.error.message);
    return body.result;
  }

  async function signIn(token) {
    const res = await fetch('login', {
      method: 'POST',
      credentials: 'same-origin',
      headers: { 'Content-Type': 'application/json' },
      body: JSON.stringify({ token: token.trim() }),
    });
    return res.ok;
  }

  // ------------------------------------------------------------ formatting

  function bytes(n) {
    if (n === null || n === undefined) return '?';
    const units = ['B', 'KB', 'MB', 'GB', 'TB'];
    let i = 0;
    while (n >= 1024 && i < units.length - 1) {
      n /= 1024;
      i++;
    }
    return `${i === 0 ? n : n.toFixed(n < 10 ? 1 : 0)} ${units[i]}`;
  }

  function duration(secs) {
    if (!isFinite(secs) || secs < 0) return '';
    secs = Math.round(secs);
    if (secs < 60) return `${secs} s left`;
    if (secs < 3600) return `${Math.round(secs / 60)} min left`;
    const h = Math.floor(secs / 3600);
    return `${h} h ${Math.round((secs % 3600) / 60)} min left`;
  }

  const STATUS = { queued: 'Queued', downloading: 'Downloading', paused: 'Paused', completed: 'Done', failed: 'Failed' };

  function nameOf(d) {
    if (d.file_name) return d.file_name;
    try {
      const u = new URL(d.url);
      return decodeURIComponent(u.pathname.split('/').pop() || u.host);
    } catch {
      return d.url;
    }
  }

  function toast(message, error = false) {
    const el = $('status');
    el.textContent = message;
    el.classList.toggle('error', error);
    el.classList.add('show');
    clearTimeout(toastTimer);
    toastTimer = setTimeout(() => el.classList.remove('show'), error ? 8000 : 4000);
  }

  function fail(e) {
    if (!(e instanceof SignedOut)) toast(e.message || String(e), true);
  }

  // ------------------------------------------------------------ link ranges

  // Same as the desktop Link Grabber: part[01:76].rar -> part01.rar ... part76.rar,
  // [1:9:2] steps by 2, several ranges multiply.
  const MAX_EXPANDED = 5000;

  function findRange(s) {
    let from = 0;
    for (;;) {
      const open = s.indexOf('[', from);
      if (open < 0) return null;
      const close = s.indexOf(']', open);
      if (close < 0) return null;
      const parts = s.slice(open + 1, close).split(':');
      const num = (p) => (/^\d{1,9}$/.test(p) ? parseInt(p, 10) : null);
      if (parts.length === 2 || parts.length === 3) {
        const a = num(parts[0]);
        const b = num(parts[1]);
        const step = parts.length === 3 ? num(parts[2]) : 1;
        if (a !== null && b !== null && step) {
          const width = parts[0].length > 1 && parts[0].startsWith('0') ? parts[0].length : 0;
          const vals = [];
          if (a <= b) for (let v = a; v <= b && vals.length < MAX_EXPANDED; v += step) vals.push(v);
          else for (let v = a; v >= b && vals.length < MAX_EXPANDED; v -= step) vals.push(v);
          return { pre: s.slice(0, open), vals: vals.map((v) => String(v).padStart(width, '0')), post: s.slice(close + 1) };
        }
      }
      from = open + 1;
    }
  }

  function expandRanges(s) {
    const r = findRange(s);
    if (!r) return [s];
    const tails = expandRanges(r.post);
    const out = [];
    for (const v of r.vals) {
      for (const t of tails) {
        if (out.length >= MAX_EXPANDED) return out;
        out.push(r.pre + v + t);
      }
    }
    return out;
  }

  // ------------------------------------------------------------ download list

  function el(tag, cls, text) {
    const e = document.createElement(tag);
    if (cls) e.className = cls;
    if (text !== undefined) e.textContent = text;
    return e;
  }

  function button(label, act, aria) {
    const b = el('button', act === 'remove' ? 'danger' : '', label);
    b.type = 'button';
    b.dataset.act = act;
    b.setAttribute('aria-label', aria);
    return b;
  }

  function makeRow(d) {
    const li = el('li', 'item');
    li.dataset.id = String(d.id);
    const r = {
      li,
      name: el('div', 'name'),
      meta: el('div', 'meta'),
      bar: el('progress'),
      error: el('div', 'error'),
      btns: el('div', 'btns'),
    };
    li.append(r.name, r.meta, r.bar, r.error, r.btns);
    rows.set(d.id, r);
    return r;
  }

  function updateRow(d) {
    const r = rows.get(d.id) || makeRow(d);
    const name = nameOf(d);
    r.name.textContent = name;
    r.name.title = d.url;
    r.li.dataset.status = d.status;
    const parts = [d.needs_link ? 'Waiting for a click in the browser' : STATUS[d.status] || d.status];
    parts.push(d.total ? `${bytes(d.downloaded)} of ${bytes(d.total)}` : bytes(d.downloaded));
    if (d.status === 'downloading') {
      parts.push(`${bytes(d.speed)}/s`);
      const left = duration(d.eta_secs);
      if (left) parts.push(left);
    }
    r.meta.textContent = parts.join(' · ');
    const pct = d.status === 'completed' ? 100 : d.total ? Math.min(100, (d.downloaded / d.total) * 100) : null;
    if (pct === null) r.bar.removeAttribute('value');
    else r.bar.value = pct;
    r.bar.max = 100;
    r.bar.setAttribute('aria-label', `Progress of ${name}`);
    r.bar.hidden = d.status === 'completed';
    r.error.textContent = d.status === 'failed' || d.status === 'paused' ? d.error || '' : '';
    // Rebuild the buttons only when the action changes, so keyboard focus stays put.
    const act = d.status === 'downloading' || d.status === 'queued' ? 'pause' : d.status === 'completed' ? '' : 'resume';
    if (r.btns.dataset.act !== act) {
      r.btns.dataset.act = act;
      r.btns.replaceChildren();
      if (act === 'pause') r.btns.append(button('Pause', 'pause', `Pause ${name}`));
      if (act === 'resume') r.btns.append(button(d.status === 'failed' ? 'Retry' : 'Resume', 'resume', `Resume ${name}`));
      r.btns.append(button('Remove', 'remove', `Remove ${name} from the list`));
    }
    return r;
  }

  function render() {
    const list = $('list');
    const sorted = [...downloads.values()].sort((a, b) => b.created_at - a.created_at || b.id - a.id);
    for (const id of rows.keys()) if (!downloads.has(id)) rows.delete(id);
    list.replaceChildren(...sorted.map((d) => updateRow(d).li));
    $('empty').hidden = sorted.length > 0;
    totals();
  }

  function totals() {
    let active = 0;
    let speed = 0;
    for (const d of downloads.values()) {
      if (d.status === 'downloading') {
        active++;
        speed += d.speed || 0;
      }
    }
    $('totals').textContent = active ? `${active} downloading · ${bytes(speed)}/s` : 'Idle';
  }

  async function load() {
    const items = query ? await rpc('history.search', { query, limit: 300 }) : await rpc('list');
    downloads.clear();
    for (const d of items) downloads.set(d.id, d);
    render();
  }

  function upsert(d) {
    if (query && !downloads.has(d.id)) return; // search results only follow their own rows
    downloads.set(d.id, d);
    if (rows.has(d.id)) {
      updateRow(d);
      totals();
    } else {
      render();
    }
  }

  // ------------------------------------------------------------ confirmations

  function renderPending() {
    const ul = $('pending');
    ul.replaceChildren(
      ...[...pending.values()].map((d) => {
        const li = el('li', 'item');
        li.dataset.id = String(d.id);
        const name = nameOf(d);
        li.append(el('div', 'name', name), el('div', 'meta', d.total ? bytes(d.total) : d.url));
        const btns = el('div', 'btns');
        btns.append(button('Start', 'start', `Start ${name}`), button('Add paused', 'later', `Add ${name} paused`), button('Remove', 'remove', `Remove ${name}`));
        li.append(btns);
        return li;
      }),
    );
    $('pending-box').hidden = pending.size === 0;
  }

  async function loadPending() {
    pending.clear();
    for (const d of await rpc('pending')) pending.set(d.id, d);
    renderPending();
  }

  // ------------------------------------------------------------ live events

  function connect() {
    if (events) events.close();
    let opened = false;
    events = new EventSource('events');
    events.onopen = () => {
      // After a reconnect, catch up on whatever was missed.
      if (opened) refresh();
      opened = true;
    };
    events.onmessage = (m) => {
      let e;
      try {
        e = JSON.parse(m.data);
      } catch {
        return;
      }
      onEvent(e);
    };
    events.onerror = () => {
      if (events.readyState !== EventSource.CLOSED) return; // the browser retries itself
      // Closed for good (e.g. signed out or the server restarted): check, then retry.
      setTimeout(() => {
        rpc('version').then(connect, (err) => {
          if (!(err instanceof SignedOut)) setTimeout(connect, 5000);
        });
      }, 3000);
    };
  }

  function onEvent(e) {
    switch (e.type) {
      case 'added':
        upsert(e.download);
        break;
      case 'updated':
        for (const d of e.downloads) upsert(d);
        break;
      case 'finished':
        upsert(e.download);
        break;
      case 'removed':
        downloads.delete(e.id);
        pending.delete(e.id);
        render();
        renderPending();
        break;
      case 'confirm':
        pending.set(e.download.id, e.download);
        renderPending();
        break;
      case 'settings_changed':
        fillSettings(e.settings);
        break;
      case 'activity':
        if (e.error) toast(e.message, true);
        break;
      case 'resync':
        refresh();
        break;
      default:
        break;
    }
  }

  function refresh() {
    load().catch(fail);
    loadPending().catch(fail);
  }

  // ------------------------------------------------------------ settings

  function fillSettings(s) {
    const speed = $('speed');
    const active = $('max-active');
    if (document.activeElement !== speed) speed.value = Math.round((s.global_speed_limit || 0) / 1024);
    if (document.activeElement !== active) active.value = s.max_active_downloads;
  }

  // ------------------------------------------------------------ screens

  function showLogin(message) {
    if (events) events.close();
    events = null;
    $('app').hidden = true;
    $('login').hidden = false;
    $('login-error').textContent = message || '';
    $('token').focus();
  }

  async function showApp() {
    $('login').hidden = true;
    $('app').hidden = false;
    connect();
    const [, , settings] = await Promise.all([load(), loadPending(), rpc('settings.get')]);
    fillSettings(settings);
  }

  async function start() {
    // A link like http://pc:4180/#token=… signs in directly; the token never reaches the
    // server logs and is removed from the address bar right away.
    const fromLink = new URLSearchParams(location.hash.slice(1)).get('token');
    if (fromLink) {
      history.replaceState(null, '', location.pathname + location.search);
      if (!(await signIn(fromLink))) {
        showLogin('That link has an old or wrong token.');
        return;
      }
    }
    try {
      await rpc('version');
    } catch (e) {
      if (!(e instanceof SignedOut)) showLogin(`Can't reach SDM: ${e.message}`);
      return;
    }
    await showApp();
  }

  function wire() {
    if (started) return;
    started = true;

    $('login-form').addEventListener('submit', async (ev) => {
      ev.preventDefault();
      const input = $('token');
      $('login-error').textContent = '';
      try {
        if (await signIn(input.value)) {
          input.value = '';
          await showApp();
        } else {
          $('login-error').textContent = 'Wrong token.';
          input.select();
        }
      } catch (e) {
        $('login-error').textContent = `Can't reach SDM: ${e.message}`;
      }
    });

    $('logout').addEventListener('click', async () => {
      try {
        await fetch('logout', { method: 'POST', credentials: 'same-origin' });
      } finally {
        downloads.clear();
        rows.clear();
        showLogin('Signed out.');
      }
    });

    $('pause-all').addEventListener('click', () => rpc('pause_all').catch(fail));
    $('resume-all').addEventListener('click', () => rpc('resume_all').catch(fail));

    const links = $('links');
    links.addEventListener('keydown', (ev) => {
      if (ev.key === 'Enter' && (ev.ctrlKey || ev.metaKey)) {
        ev.preventDefault();
        $('add-form').requestSubmit();
      }
    });
    $('add-form').addEventListener('submit', async (ev) => {
      ev.preventDefault();
      const start = !$('add-paused').checked;
      const urls = links.value
        .split(/\r?\n/)
        .map((l) => l.trim())
        .filter(Boolean)
        .flatMap(expandRanges)
        .slice(0, 10000);
      if (!urls.length) return;
      try {
        const r = await rpc('add_batch', urls.map((url) => ({ url, start, source: 'web' })));
        const failed = r.failed || [];
        links.value = failed.map((f) => f.url).join('\n');
        if (failed.length) toast(`Added ${r.added.length}; ${failed.length} failed: ${failed[0].error}`, true);
        else toast(`Added ${r.added.length} download${r.added.length === 1 ? '' : 's'}`);
      } catch (e) {
        fail(e);
      }
    });

    $('list').addEventListener('click', async (ev) => {
      const b = ev.target.closest('button[data-act]');
      if (!b) return;
      const id = Number(b.closest('li').dataset.id);
      const d = downloads.get(id);
      try {
        if (b.dataset.act === 'remove') {
          if (!confirm(`Remove "${d ? nameOf(d) : id}" from the list? The file stays on the PC.`)) return;
          await rpc('remove', { id });
        } else {
          await rpc(b.dataset.act, { id });
        }
      } catch (e) {
        fail(e);
      }
    });

    $('pending').addEventListener('click', async (ev) => {
      const b = ev.target.closest('button[data-act]');
      if (!b) return;
      const id = Number(b.closest('li').dataset.id);
      try {
        if (b.dataset.act === 'remove') await rpc('remove', { id });
        else await rpc('confirm', { id, start: b.dataset.act === 'start' });
        pending.delete(id);
        renderPending();
      } catch (e) {
        fail(e);
      }
    });

    let searchTimer = 0;
    $('search').addEventListener('input', (ev) => {
      clearTimeout(searchTimer);
      searchTimer = setTimeout(() => {
        query = ev.target.value.trim();
        load().catch(fail);
      }, 250);
    });

    $('settings-form').addEventListener('submit', async (ev) => {
      ev.preventDefault();
      const kb = Math.max(0, Math.floor(Number($('speed').value) || 0));
      const active = Math.min(64, Math.max(1, Math.floor(Number($('max-active').value) || 1)));
      try {
        const s = await rpc('settings.get');
        s.global_speed_limit = kb * 1024;
        s.max_active_downloads = active;
        fillSettings(await rpc('settings.set', s));
        toast(kb ? `Speed limit ${kb} KB/s` : 'No speed limit');
      } catch (e) {
        fail(e);
      }
    });
  }

  document.addEventListener('DOMContentLoaded', () => {
    wire();
    start().catch(fail);
  });
})();
