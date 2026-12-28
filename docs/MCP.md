# MCP server (`sdm-mcp`)

`sdm-mcp.exe` lets AI agents (Claude Code, Claude Desktop, IDE agents, any [Model Context Protocol](https://modelcontextprotocol.io) client) see what Super Download Manager is downloading. If you allow it, agents can also queue downloads for you.

It is a small program that the agent's app starts for you. It talks MCP over its standard input and output, and passes each request to the running SDM service over the same local pipe the SDM window and `sdm-cli` use. It opens no network port and reads no SDM files directly.

## Tools

Always available (read-only):

| Tool | What it does |
|---|---|
| `list_downloads` | The downloads in the main list, newest first. Optional `status` (`queued`, `downloading`, `paused`, `completed`, `failed`, `active`, `unfinished`), `queue` (id or name) and `limit` (default 100). |
| `get_download` | One download by `id` (from the list or History): state, progress, folder and file, the request headers, the expected checksum and the resume-state file. Header values that carry credentials (`Cookie`, `Authorization`, anything named like a token, key or session) are shown as `(hidden)`. |
| `search_downloads` | The list and History, searched with SDM's search language, for example `ubuntu ext:iso size:>1GB after:30d`. Optional `history_only` and `limit` (default 50). |
| `service_status` | SDM's version, active downloads, total speed, how many downloads are in each state, the queues, and what this MCP server allows. |

Only with `--allow-write`:

| Tool | What it does |
|---|---|
| `add_download` | Queue an `http(s)` link. Optional `folder`, `name`, `queue` (id or name), `start` (default true; false adds it paused), `kind` (`http`, `hls`, `media` for a video page through yt-dlp) and `checksum` (`sha256:…`). SDM's rules and site profiles apply as usual. A name that already exists gets a number added; the "download info" dialog is never shown. In SDM the download's source is `mcp`. |
| `pause_download` / `resume_download` | Pause or resume a download by `id`. |
| `remove_download` | Remove a download from the list by `id`. The file stays on disk. |

Every result comes back as JSON, both as `structuredContent` and as text. When the service refuses (unknown id, bad link, …) the agent gets a tool error with the service's message. If SDM isn't running, every tool call fails with a message asking the user to start it.

## Safety model

- **Read-only by default.** Started without options, the server lists only the four read tools. The write tools don't appear in `tools/list`. If an agent calls one by name anyway, the call is refused before anything reaches SDM.
- **`--allow-write`** (or environment variable `SDM_MCP_ALLOW_WRITE=1`) adds `add_download`, `pause_download`, `resume_download` and `remove_download`. These start real network transfers that write to your disk. Only `http://` and `https://` links are accepted.
- **Files are never deleted** unless you also pass **`--allow-delete`** (or `SDM_MCP_ALLOW_DELETE=1`) and the agent asks for it with `delete_files: true`. Without the flag, `delete_files` isn't in the tool's schema, and a call that sets it is refused with nothing removed. `--allow-delete` without `--allow-write` does nothing.
- **The service isn't started for the agent** unless you pass **`--launch-service`**. In that case `sdm-mcp` starts `sdm.exe` from its own folder when SDM isn't running, the same way the browser extension does.
- Settings, rules, History cleanup, opening files, running programs and the other service methods are not offered at all.
- Credentials in saved request headers are hidden from `get_download`. Download links themselves are shown as stored, and some links carry a signed token.
- The pipe accepts only local clients of the same Windows user, so `sdm-mcp` can do no more than that user can already do in SDM.

| You start it with | Tools listed | Can delete files |
|---|---|---|
| (nothing) | 4 read tools | no |
| `--allow-write` | 8 | no |
| `--allow-write --allow-delete` | 8 (`remove_download` gains `delete_files`) | only when asked with `delete_files: true` |

## Setup

`sdm-mcp.exe` is installed next to `sdm.exe`, by default in `%LOCALAPPDATA%\Programs\SuperDownloadManager`.

### Claude Code

Read-only:

```
claude mcp add sdm -- "%LOCALAPPDATA%\Programs\SuperDownloadManager\sdm-mcp.exe"
```

Allow adding and managing downloads:

```
claude mcp add sdm -- "%LOCALAPPDATA%\Programs\SuperDownloadManager\sdm-mcp.exe" --allow-write
```

In PowerShell, write `$env:LOCALAPPDATA` in place of `%LOCALAPPDATA%`. Add `--scope user` to use it in every project. Check it with `claude mcp list`, or with `/mcp` inside Claude Code.

### Any MCP client (JSON config)

Most clients (Claude Desktop's `claude_desktop_config.json`, a project's `.mcp.json`, Cursor, VS Code, …) accept this shape. JSON doesn't expand `%LOCALAPPDATA%`, so write the full path:

```json
{
  "mcpServers": {
    "sdm": {
      "command": "C:\\Users\\YOU\\AppData\\Local\\Programs\\SuperDownloadManager\\sdm-mcp.exe",
      "args": []
    }
  }
}
```

Allowing writes through the environment instead of an argument:

```json
{
  "mcpServers": {
    "sdm": {
      "command": "C:\\Users\\YOU\\AppData\\Local\\Programs\\SuperDownloadManager\\sdm-mcp.exe",
      "args": ["--launch-service"],
      "env": { "SDM_MCP_ALLOW_WRITE": "1" }
    }
  }
}
```

### Trying it by hand

`sdm-mcp.exe --help` lists the options. The server reads one JSON-RPC message per line:

```
{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"me","version":"1"}}}
{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"service_status","arguments":{}}}
```

It writes only MCP messages to standard output. Its one start-up line (version and access mode) goes to standard error.

## Protocol notes

- Transport: stdio, newline-delimited JSON-RPC 2.0. Batches are accepted.
- Protocol revisions: 2025-11-25, 2025-06-18, 2025-03-26 and 2024-11-05. The server answers with the client's revision when it knows it, and with the newest otherwise.
- Methods: `initialize`, `ping`, `tools/list`, `tools/call`. Notifications such as `notifications/initialized` and `notifications/cancelled` are accepted and ignored. Anything else gets "method not found". The server offers only tools, with no resources, prompts or logging.
- Each tool carries `annotations` (`readOnlyHint`, `destructiveHint`, `idempotentHint`, `openWorldHint`), so clients can choose which calls to confirm with you.
- Each tool call opens its own connection to the service and gives up after 30 s, so a restart of SDM between calls is harmless.

## Implementation

The protocol is written by hand in `apps/sdm-mcp/src/server.rs`, in about 180 lines without its tests, rather than with the official `rmcp` SDK. A tools-only stdio server needs four methods. Hand-written, the release `sdm-mcp.exe` is about 800 KB and depends only on tokio, serde, serde_json and SDM's own `sdm-ipc` and `sdm-proto`. As a comparison, an empty `rmcp` 3.12 server with one dummy tool and no SDM code builds to 1.7 MB and pulls in schemars, its macros, futures and tokio-util, with no gain in what this server can do.

`apps/sdm-mcp/tests/stdio.rs` compiles the service's real dispatch (`apps/sdm-service/src/rpc.rs`) with a real `Manager` on a private pipe and data folder. It then drives `sdm-mcp.exe` over stdio, covering:

- the read-only tool list;
- adding a download and letting it finish;
- pause, resume and remove;
- the delete guard;
- the "not running" message.
