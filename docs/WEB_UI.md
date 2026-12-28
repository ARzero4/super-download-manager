# Web UI and headless mode (roadmap 8.7)

The service (`sdm.exe`) can serve a small web page and an HTTP version of its JSON-RPC API,
so SDM can be controlled from a phone or another computer. It is **off by default**.

## Turning it on

Settings (in `sdm_proto::Settings`, saved with the other settings):

| Field | Default | Meaning |
|---|---|---|
| `web_enabled` | `false` | Run the web server. |
| `web_port` | `4180` | TCP port (0 = 4180). |
| `web_bind` | `"127.0.0.1"` | Listen address. `127.0.0.1` = this PC only; a LAN address or `0.0.0.0` = other devices too. |
| `web_token` | `""` | Access token. Generated (128 random bits, 32 hex digits) the first time the server is enabled. Set it to `""` to make a new one, which signs everyone out. |

The service watches the settings: enabling, disabling, or changing the port, address or token
starts, stops or restarts the server right away (all sessions and live streams end).

Sign in by typing the token, or open `http://<pc>:4180/#token=<token>`. The page reads the
token from the `#` part, which browsers never send to servers, and removes it from the address bar.

## Headless

`sdm.exe --headless` runs the service without the tray icon and never starts the desktop UI
(captured downloads that need confirming wait in the web UI's "Waiting for you" list). It
logs to the console and still serves the named pipe, plus the web UI if it is enabled. Stop
it with Ctrl+C.

## API

- `POST /rpc`: one JSON-RPC 2.0 request (`{"jsonrpc":"2.0","id":1,"method":"list","params":null}`).
  It uses the same dispatch as the named pipe. Batches are not supported. A request without
  an `id` gets `204`.
- `GET /events`: Server-Sent Events. Each `data:` line is one `Event`, the same JSON the pipe's
  `subscribe` sends. `{"type":"resync"}` means events were missed and the list should be
  reloaded. A `: ping` comment is sent every 15 s.
- `POST /login` with `{"token":"…"}` sets the `sdm_session` cookie (HttpOnly, SameSite=Strict,
  30 days). `POST /logout` ends the session.

Scripts use `Authorization: Bearer <token>`:

```sh
curl -H "Authorization: Bearer $TOKEN" -d '{"jsonrpc":"2.0","id":1,"method":"status"}' http://127.0.0.1:4180/rpc
```

## Security model

- Everything except the static page needs the token or a session made with it. Both are
  compared in constant time. A wrong login waits 400 ms. Anything else gets `401`.
- `Host` must be an IP address, `localhost`, the computer name (or `<name>.local`), or the
  configured bind name. Any other name gets `403`. This blocks DNS rebinding.
- A `POST` that carries `Origin` must come from the same origin, and `Sec-Fetch-Site` must be
  `same-origin` or `none`. Cross-site requests get `403`. The session cookie is
  `SameSite=Strict`.
- Every response carries `Cache-Control: no-store`, `X-Content-Type-Options: nosniff`,
  `X-Frame-Options: DENY`, `Referrer-Policy: no-referrer` and a strict CSP: `default-src
  'none'; script-src 'self'; style-src 'self'; connect-src 'self'` (no inline script, no
  third-party content). The page builds the DOM with `textContent` only.
- Only allow-listed methods run; anything else gets `403` with JSON-RPC error `-32001`. A
  method added to the pipe later stays local until someone reviews it and adds it to
  `ALLOWED` in `apps/sdm-service/src/web.rs`.
- Over the web, downloads always go where SDM's settings and rules put them:
  - `dest_dir` is refused.
  - A file name may not contain a folder.
  - After-download actions are limited to extract, webhook, and move/copy into a folder
    inside the download folder. "Open" and "Run" are refused.
- Settings over the web follow an allowlist (`WEB_SETTABLE` in `web.rs`, since
  2026-12-06): speed and connection limits, the alternative speed and its schedule, the
  download schedule, start paused, notifications and sounds, quotas, media preferences, and
  torrent upload and seeding limits. Every other field keeps its current value, whatever
  the request says. That includes the update feed and auto-update, the download folder,
  watched folders, proxies and the adapter, after-download actions, the finish action, and
  the `web_*` fields. `settings.set` takes a whole Settings object. `settings.update` takes
  only the fields to change (`{"alt_speed": true}`) and returns the full Settings. Unknown
  field names or wrong types are an error, and nothing changes. `web_token`,
  `allowed_programs` and `archive_passwords` are left out of everything sent to a web client,
  including `settings_changed` events.
- `add`, `add_batch` and `confirm` refuse `on_duplicate: "overwrite"`.
- Limits: request body 4 MiB (`/login` 4 KiB), 64 open connections, 15 s to send the
  headers, 32 sessions.
- The server speaks plain HTTP. For access from outside the home network, use a VPN (for
  example Tailscale or WireGuard) or a TLS reverse proxy. The proxy must pass `Host` through
  as an IP address or the bind name. The `Host` check rejects public domain names, and
  `POST`s from a different origin are refused.

### Methods

Allowed: `version`, `status`, `list`, `get`, `segments`, `details`, `add`, `add_batch`,
`pause`, `resume`, `remove`, `pause_all`, `resume_all`, `pending`, `confirm`,
`settings.get`, `settings.set`, `settings.update`, `set_limit`, `history.search`, `history.count`, `history.clear`,
`history.archive_now`, `queues.get`, `queues.set`, `queues.move`, `rules.get`,
`profiles.get`, `tools.status`, `pages.state`, `hash`, `status.bar`, `speed.set`,
`speed.history`, `connections`, `log`, `headers`.

Refused:

| Method | Why |
|---|---|
| `open_file`, `open_folder` | Open a file or Explorer on the PC. |
| `open_page`, `pages.open`, `pages.stop` | Open browser tabs on the PC. |
| `show_window`, `grab.open`, `grab.add`, `grab.close`, `grab.pending` | Desktop UI and Link Grabber dialogs (`grab.add` takes a folder). |
| `quit` | Stops the service. |
| `tools.install_ffmpeg`, `tools.install_ytdlp` | Download and install programs. |
| `media.choices` | Runs yt-dlp on the PC. |
| `probe`, `refresh_url` | Fetch any address from the PC; not needed remotely. |
| `import.idm`, `import.file` | Read another program's data or any local file. |
| `backup.import` | Replaces every setting, including allowed programs. |
| `backup.export` | Contains archive passwords and allowed programs. |
| `rules.set`, `rules.test` | Rules can run programs and write to any folder. |
| `profiles.set` | Profiles can write to any folder. |
| `subscribe` | Use `GET /events` instead. |
| `toast.activate` | Opens files and Explorer on the PC (notification buttons). |
| `tray.rect`, `ui.show_target` | Desktop tray flyout only. |
