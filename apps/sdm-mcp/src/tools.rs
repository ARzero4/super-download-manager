//! The tools: what they are called, their JSON schemas, and how each maps to service calls.

use crate::backend::Backend;
use sdm_proto::{AddRequest, DownloadInfo, Status};
use serde_json::{Map, Value, json};

/// What the agent may do. Read tools are always available.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Access {
    /// Add, pause, resume and remove downloads.
    pub write: bool,
    /// `remove_download` may also delete the downloaded files (needs `write` too).
    pub delete: bool,
}

const READ_TOOLS: [&str; 4] = ["list_downloads", "get_download", "search_downloads", "service_status"];
const WRITE_TOOLS: [&str; 4] = ["add_download", "pause_download", "resume_download", "remove_download"];

const STATUS_FILTERS: [&str; 7] = ["queued", "downloading", "paused", "completed", "failed", "active", "unfinished"];

/// Tool definitions for `tools/list`. Write tools are absent unless writing is allowed.
pub fn definitions(access: Access) -> Vec<Value> {
    let read_only = json!({ "readOnlyHint": true, "destructiveHint": false, "idempotentHint": true, "openWorldHint": false });
    let id = json!({ "type": "integer", "description": "Download id, as returned by list_downloads or search_downloads." });
    let mut tools = vec![
        json!({
            "name": "list_downloads",
            "title": "List downloads",
            "description": "List the downloads in Super Download Manager's main list (not History), newest first. \
                Each entry has id, url, file_name, file_path, dest_dir, status (queued, downloading, paused, completed, failed), \
                total and downloaded bytes, progress_percent, speed (bytes/s), eta_secs, error, category, queue and created_at / completed_at (Unix ms). \
                Use search_downloads to look through History or by name, site, size or date.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "status": {
                        "type": "string",
                        "enum": STATUS_FILTERS,
                        "description": "Only downloads in this state. 'active' = queued or downloading; 'unfinished' = anything not completed."
                    },
                    "queue": { "type": "string", "description": "Only downloads of this queue (id or name, e.g. 'main'). See service_status for the queues." },
                    "limit": { "type": "integer", "minimum": 1, "maximum": 1000, "default": 100, "description": "Most entries to return." }
                },
                "additionalProperties": false
            },
            "annotations": read_only,
        }),
        json!({
            "name": "get_download",
            "title": "Get one download",
            "description": "Everything SDM knows about one download (list or History): its current state and progress, \
                the request headers it uses (credentials such as cookies are hidden), the expected checksum, and the resume-state file.",
            "inputSchema": {
                "type": "object",
                "properties": { "id": id },
                "required": ["id"],
                "additionalProperties": false
            },
            "annotations": read_only,
        }),
        json!({
            "name": "search_downloads",
            "title": "Search downloads",
            "description": "Search the download list and History with SDM's search language, newest first. \
                Plain words must all appear in the file name or link; -word excludes; \"two words\" is a phrase. Filters: \
                site:github.com, ext:iso or ext:iso,img, type:video (video, music, images, documents, programs, archives, general), \
                size:>1GB / size:<10MB / size:100MB..2GB, status:failed / is:done (completed, failed, paused, queued, active, unfinished), \
                after:2026-11-01, before:2026-12-01, after:7d (also 12h, 2w). Example: 'ubuntu ext:iso size:>1GB after:30d'.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "query": { "type": "string", "description": "Search text in SDM's search language; empty matches everything." },
                    "history_only": { "type": "boolean", "default": false, "description": "Search only History (finished downloads moved out of the list)." },
                    "limit": { "type": "integer", "minimum": 1, "maximum": 1000, "default": 50, "description": "Most results to return." }
                },
                "required": ["query"],
                "additionalProperties": false
            },
            "annotations": read_only,
        }),
        json!({
            "name": "service_status",
            "title": "SDM status",
            "description": "Whether Super Download Manager is running and what it is doing: version, number of active downloads, \
                total speed (bytes/s), how many downloads are in each state, the named queues, and which actions this MCP server allows \
                (adding/pausing/removing downloads and deleting files are off unless the user turned them on).",
            "inputSchema": { "type": "object", "properties": {}, "additionalProperties": false },
            "annotations": read_only,
        }),
    ];
    if !access.write {
        return tools;
    }
    tools.push(json!({
        "name": "add_download",
        "title": "Add a download",
        "description": "Queue an http(s) or ftp(s) link in Super Download Manager. It starts right away unless start is false (or the queue is stopped). \
            Without folder, SDM picks the folder from its settings and rules (usually Downloads\\<category>). \
            If a file with that name exists, the new one gets a numbered name. Returns the new download (use its id with get_download to follow progress).",
        "inputSchema": {
            "type": "object",
            "properties": {
                "url": { "type": "string", "description": "The http:// or https:// address of the file (or of a video page when kind is 'media')." },
                "folder": { "type": "string", "description": "Absolute folder to save into, e.g. C:\\Users\\me\\Downloads\\ISOs." },
                "name": { "type": "string", "description": "File name to save as (default: from the server or the link)." },
                "queue": { "type": "string", "description": "Queue id or name (default 'main'). See service_status." },
                "start": { "type": "boolean", "default": true, "description": "false adds it paused." },
                "kind": {
                    "type": "string",
                    "enum": ["http", "hls", "dash", "media"],
                    "description": "Normally detected. 'hls' = an .m3u8 stream; 'media' = a video page downloaded with yt-dlp."
                },
                "checksum": { "type": "string", "description": "Expected hash, e.g. 'sha256:<hex>'; the file is verified before it is finalized." }
            },
            "required": ["url"],
            "additionalProperties": false
        },
        "annotations": { "readOnlyHint": false, "destructiveHint": false, "idempotentHint": false, "openWorldHint": true },
    }));
    let state_change = json!({ "readOnlyHint": false, "destructiveHint": false, "idempotentHint": true, "openWorldHint": false });
    for (name, title, what) in [
        ("pause_download", "Pause a download", "Pause a queued or running download; it keeps what it already has and can be resumed. Returns the download."),
        ("resume_download", "Resume a download", "Resume a paused or failed download (it continues where it stopped when the server allows). Returns the download."),
    ] {
        tools.push(json!({
            "name": name,
            "title": title,
            "description": what,
            "inputSchema": { "type": "object", "properties": { "id": id }, "required": ["id"], "additionalProperties": false },
            "annotations": state_change,
        }));
    }
    let mut props = Map::new();
    props.insert("id".into(), id);
    let description = if access.delete {
        props.insert(
            "delete_files".into(),
            json!({ "type": "boolean", "default": false, "description": "Also delete the downloaded file and any partial data from disk. Cannot be undone." }),
        );
        "Remove a download from SDM's list. The file on disk stays unless delete_files is true."
    } else {
        "Remove a download from SDM's list. Files on disk are never deleted by this server."
    };
    tools.push(json!({
        "name": "remove_download",
        "title": "Remove a download",
        "description": description,
        "inputSchema": { "type": "object", "properties": props, "required": ["id"], "additionalProperties": false },
        "annotations": { "readOnlyHint": false, "destructiveHint": true, "idempotentHint": true, "openWorldHint": false },
    }));
    tools
}

/// Run a tool. `None` = no tool by that name exists at all. `Some(Err)` is a tool error the
/// agent sees (bad arguments, a refused action, the service's own message).
pub async fn call<B: Backend>(b: &B, access: Access, name: &str, args: &Map<String, Value>) -> Option<Result<Value, String>> {
    if WRITE_TOOLS.contains(&name) && !access.write {
        return Some(Err(format!(
            "{name} is disabled: this SDM MCP server is read-only. The user can allow changes by starting sdm-mcp with --allow-write."
        )));
    }
    if !READ_TOOLS.contains(&name) && !WRITE_TOOLS.contains(&name) {
        return None;
    }
    let a = Args(args);
    Some(match name {
        "list_downloads" => list(b, &a).await,
        "get_download" => get(b, &a).await,
        "search_downloads" => search(b, &a).await,
        "service_status" => status(b, access).await,
        "add_download" => add(b, &a).await,
        "pause_download" | "resume_download" => pause_resume(b, name == "pause_download", &a).await,
        _ => remove(b, access, &a).await,
    })
}

/// Typed access to tool arguments with messages the agent can act on.
struct Args<'a>(&'a Map<String, Value>);

impl Args<'_> {
    fn id(&self) -> Result<i64, String> {
        match self.0.get("id") {
            Some(v) => v.as_i64().ok_or_else(|| format!("id must be an integer download id, not {v}")),
            None => Err("missing id (the download's number from list_downloads)".into()),
        }
    }

    fn str(&self, key: &str) -> Result<Option<&str>, String> {
        match self.0.get(key) {
            None | Some(Value::Null) => Ok(None),
            Some(Value::String(s)) => Ok(Some(s.trim()).filter(|s| !s.is_empty())),
            Some(v) => Err(format!("{key} must be a string, not {v}")),
        }
    }

    fn bool(&self, key: &str, default: bool) -> Result<bool, String> {
        match self.0.get(key) {
            None | Some(Value::Null) => Ok(default),
            Some(Value::Bool(b)) => Ok(*b),
            Some(v) => Err(format!("{key} must be true or false, not {v}")),
        }
    }

    fn limit(&self, default: u64) -> Result<usize, String> {
        match self.0.get("limit") {
            None | Some(Value::Null) => Ok(default as usize),
            Some(v) => match v.as_u64() {
                Some(n @ 1..=1000) => Ok(n as usize),
                _ => Err(format!("limit must be a whole number from 1 to 1000, not {v}")),
            },
        }
    }
}

fn decode<T: serde::de::DeserializeOwned>(v: Value) -> Result<T, String> {
    serde_json::from_value(v).map_err(|e| format!("unexpected answer from the SDM service: {e}"))
}

/// A download as JSON plus `progress_percent` (when the size is known).
fn with_progress(mut v: Value) -> Value {
    if let Some(o) = v.as_object_mut() {
        let total = o.get("total").and_then(Value::as_u64).filter(|&t| t > 0);
        let done = o.get("downloaded").and_then(Value::as_u64).unwrap_or(0);
        let pct = total.map(|t| ((done as f64 * 1000.0 / t as f64).round() / 10.0).min(100.0));
        o.insert("progress_percent".into(), pct.map_or(Value::Null, Value::from));
    }
    v
}

fn downloads_json(list: Vec<DownloadInfo>) -> Vec<Value> {
    list.into_iter().map(|d| with_progress(serde_json::to_value(d).unwrap_or_default())).collect()
}

fn status_filter(s: &str) -> Result<fn(Status) -> bool, String> {
    Ok(match s.to_ascii_lowercase().as_str() {
        "queued" => |s| s == Status::Queued,
        "downloading" => |s| s == Status::Downloading,
        "paused" => |s| s == Status::Paused,
        "completed" | "done" => |s| s == Status::Completed,
        "failed" => |s| s == Status::Failed,
        "active" => Status::is_active,
        "unfinished" => |s| s != Status::Completed,
        other => return Err(format!("unknown status '{other}'; use one of {}", STATUS_FILTERS.join(", "))),
    })
}

/// Resolve a queue given by id or (case-insensitive) name to its id.
async fn queue_id<B: Backend>(b: &B, wanted: &str) -> Result<String, String> {
    let queues: Vec<sdm_proto::Queue> = decode(b.call("queues.get", Value::Null).await?)?;
    queues
        .iter()
        .find(|q| q.id == wanted)
        .or_else(|| queues.iter().find(|q| q.id.eq_ignore_ascii_case(wanted) || q.name.eq_ignore_ascii_case(wanted)))
        .map(|q| q.id.clone())
        .ok_or_else(|| {
            let names: Vec<String> = queues.iter().map(|q| format!("{} ({})", q.id, q.name)).collect();
            format!("there is no queue '{wanted}'; the queues are: {}", names.join(", "))
        })
}

async fn list<B: Backend>(b: &B, a: &Args<'_>) -> Result<Value, String> {
    let filter = a.str("status")?.map(status_filter).transpose()?;
    let limit = a.limit(100)?;
    let queue = match a.str("queue")? {
        Some(q) => Some(queue_id(b, q).await?),
        None => None,
    };
    let mut all: Vec<DownloadInfo> = decode(b.call("list", Value::Null).await?)?;
    all.retain(|d| filter.is_none_or(|f| f(d.status)) && queue.as_ref().is_none_or(|q| &d.queue == q));
    all.sort_by(|x, y| y.created_at.cmp(&x.created_at).then(y.id.cmp(&x.id)));
    let total = all.len();
    all.truncate(limit);
    Ok(json!({ "total": total, "returned": all.len(), "downloads": downloads_json(all) }))
}

/// Request headers that carry credentials; their values never reach the agent.
fn is_secret_header(name: &str) -> bool {
    let n = name.to_ascii_lowercase();
    matches!(n.as_str(), "cookie" | "authorization" | "proxy-authorization")
        || ["token", "secret", "auth", "api-key", "apikey", "session", "password"].iter().any(|w| n.contains(w))
}

async fn get<B: Backend>(b: &B, a: &Args<'_>) -> Result<Value, String> {
    let id = a.id()?;
    let d: sdm_proto::Details = decode(b.call("details", json!({ "id": id })).await?)?;
    let headers: Vec<Value> = d
        .headers
        .iter()
        .map(|(k, v)| json!({ "name": k, "value": if is_secret_header(k) { "(hidden)" } else { v.as_str() } }))
        .collect();
    Ok(json!({
        "download": with_progress(serde_json::to_value(d.info).unwrap_or_default()),
        "headers": headers,
        "checksum": d.checksum,
        "state_path": d.state_path,
    }))
}

async fn search<B: Backend>(b: &B, a: &Args<'_>) -> Result<Value, String> {
    let query = match a.0.get("query") {
        None | Some(Value::Null) => String::new(),
        Some(Value::String(s)) => s.clone(),
        Some(v) => return Err(format!("query must be a string, not {v}")),
    };
    let limit = a.limit(50)?;
    let history_only = a.bool("history_only", false)?;
    let found: Vec<DownloadInfo> =
        decode(b.call("history.search", json!({ "query": query, "history_only": history_only, "limit": limit })).await?)?;
    Ok(json!({ "query": query, "returned": found.len(), "downloads": downloads_json(found) }))
}

async fn status<B: Backend>(b: &B, access: Access) -> Result<Value, String> {
    let version = b.call("version", Value::Null).await?;
    let st = b.call("status", Value::Null).await?;
    let list: Vec<DownloadInfo> = decode(b.call("list", Value::Null).await?)?;
    let queues: Vec<sdm_proto::Queue> = decode(b.call("queues.get", Value::Null).await?)?;
    let mut counts = Map::new();
    for s in [Status::Queued, Status::Downloading, Status::Paused, Status::Completed, Status::Failed] {
        counts.insert(s.as_str().into(), list.iter().filter(|d| d.status == s).count().into());
    }
    Ok(json!({
        "running": true,
        "app_version": version.get("app"),
        "protocol": version.get("protocol"),
        "active_downloads": st.get("active"),
        "speed_bytes_per_sec": st.get("speed"),
        "downloads_in_list": list.len(),
        "by_status": counts,
        "queues": queues.iter().map(|q| json!({
            "id": q.id, "name": q.name, "stopped": q.stopped, "max_active": q.max_active, "speed_limit": q.speed_limit,
        })).collect::<Vec<_>>(),
        "mcp_access": {
            "read": true,
            "add_pause_resume_remove": access.write,
            "delete_files": access.write && access.delete,
        },
    }))
}

async fn add<B: Backend>(b: &B, a: &Args<'_>) -> Result<Value, String> {
    let url = a.str("url")?.ok_or("missing url")?.to_string();
    if !sdm_proto::is_download_url(&url) {
        return Err(format!("only http(s):// and ftp(s):// links can be downloaded, not '{url}'"));
    }
    let queue = match a.str("queue")? {
        Some(q) => Some(queue_id(b, q).await?),
        None => None,
    };
    let kind = a.str("kind")?.map(str::to_ascii_lowercase);
    if let Some(k) = kind.as_deref().filter(|k| !matches!(*k, "http" | "hls" | "dash" | "media")) {
        return Err(format!("kind must be http, hls or media, not '{k}'"));
    }
    let req = AddRequest {
        url,
        // The service runs in another folder: a relative folder is taken from ours.
        dest_dir: a.str("folder")?.map(|f| std::path::absolute(f).map_or_else(|_| f.to_string(), |p| p.to_string_lossy().into_owned())),
        file_name: a.str("name")?.map(str::to_string),
        start: a.bool("start", true)?,
        source: Some("mcp".into()),
        kind,
        checksum: a.str("checksum")?.map(str::to_string),
        queue,
        // An agent can't answer the download-info dialog; duplicates get a numbered name.
        confirm: Some(false),
        on_duplicate: Some("rename".into()),
        ..Default::default()
    };
    let params = serde_json::to_value(&req).map_err(|e| e.to_string())?;
    let d = b.call("add", params).await?;
    Ok(json!({ "download": with_progress(d) }))
}

async fn pause_resume<B: Backend>(b: &B, pause: bool, a: &Args<'_>) -> Result<Value, String> {
    let id = a.id()?;
    b.call(if pause { "pause" } else { "resume" }, json!({ "id": id })).await?;
    let mut d = b.call("get", json!({ "id": id })).await?;
    // A running download stops a moment later (its connections wind down); report the
    // settled state rather than "downloading".
    for _ in 0..30 {
        if !pause || d["status"] != "downloading" {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        d = b.call("get", json!({ "id": id })).await?;
    }
    Ok(json!({ "download": with_progress(d) }))
}

async fn remove<B: Backend>(b: &B, access: Access, a: &Args<'_>) -> Result<Value, String> {
    let id = a.id()?;
    let delete = a.bool("delete_files", false)?;
    if delete && !access.delete {
        return Err("deleting files is disabled for this MCP server; nothing was removed. \
            Remove without delete_files (the file stays on disk), or the user can start sdm-mcp with --allow-delete."
            .into());
    }
    b.call("remove", json!({ "id": id, "delete_files": delete })).await?;
    Ok(json!({ "removed": id, "files_deleted": delete }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn write_tools_only_when_allowed() {
        let names = |acc| definitions(acc).iter().map(|t| t["name"].as_str().unwrap().to_string()).collect::<Vec<_>>();
        assert_eq!(names(Access::default()), READ_TOOLS);
        let rw = names(Access { write: true, delete: false });
        assert_eq!(rw.len(), 8);
        assert!(WRITE_TOOLS.iter().all(|w| rw.iter().any(|n| n == w)));
        // Every schema is an object schema and every tool says whether it is read-only.
        for t in definitions(Access { write: true, delete: true }) {
            assert_eq!(t["inputSchema"]["type"], "object", "{}", t["name"]);
            assert!(t["annotations"]["readOnlyHint"].is_boolean());
            assert!(t["description"].as_str().unwrap().len() > 20);
        }
    }

    #[test]
    fn delete_files_only_in_schema_with_allow_delete() {
        let remove = |acc| definitions(acc).into_iter().find(|t| t["name"] == "remove_download").unwrap();
        assert!(remove(Access { write: true, delete: false })["inputSchema"]["properties"].get("delete_files").is_none());
        assert!(remove(Access { write: true, delete: true })["inputSchema"]["properties"].get("delete_files").is_some());
    }

    #[test]
    fn secrets_are_recognised() {
        for h in ["Cookie", "authorization", "X-Auth-Token", "X-Api-Key", "Proxy-Authorization"] {
            assert!(is_secret_header(h), "{h}");
        }
        for h in ["User-Agent", "Referer", "Accept"] {
            assert!(!is_secret_header(h), "{h}");
        }
    }

    #[test]
    fn progress() {
        assert_eq!(with_progress(json!({ "total": 200, "downloaded": 50 }))["progress_percent"], 25.0);
        assert_eq!(with_progress(json!({ "total": null, "downloaded": 50 }))["progress_percent"], Value::Null);
    }
}
