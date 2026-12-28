//! The MCP side: JSON-RPC 2.0 messages, one per line on stdin/stdout (the MCP stdio
//! transport). Only what a tools-only server needs: `initialize`, `ping`, `tools/list`,
//! `tools/call`; notifications (`notifications/initialized`, `notifications/cancelled`, …)
//! are accepted and ignored.

use crate::backend::Backend;
use crate::tools::{self, Access};
use serde_json::{Map, Value, json};
use std::sync::Arc;
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::sync::mpsc;

/// Protocol revisions this server speaks, newest first. The tools subset used here is the
/// same in all of them.
const PROTOCOL_VERSIONS: [&str; 4] = ["2025-11-25", "2025-06-18", "2025-03-26", "2024-11-05"];

const PARSE_ERROR: i64 = -32700;
const INVALID_REQUEST: i64 = -32600;
const METHOD_NOT_FOUND: i64 = -32601;
const INVALID_PARAMS: i64 = -32602;

pub struct Server<B> {
    backend: B,
    access: Access,
}

fn error(id: Value, code: i64, message: impl Into<String>) -> Value {
    json!({ "jsonrpc": "2.0", "id": id, "error": { "code": code, "message": message.into() } })
}

/// A `tools/call` result. Results are objects, sent both as structured content and as JSON
/// text (for clients that only read text).
fn tool_result(r: Result<Value, String>) -> Value {
    match r {
        Ok(v) => json!({
            "content": [{ "type": "text", "text": v.to_string() }],
            "structuredContent": v,
            "isError": false,
        }),
        Err(msg) => json!({ "content": [{ "type": "text", "text": msg }], "isError": true }),
    }
}

impl<B: Backend> Server<B> {
    pub fn new(backend: B, access: Access) -> Self {
        Self { backend, access }
    }

    fn instructions(&self) -> String {
        let mut s = String::from(
            "Super Download Manager (SDM) is the user's download manager on this PC. Use these tools to see what it is \
             downloading or has downloaded (list_downloads, search_downloads for History, get_download, service_status).",
        );
        if self.access.write {
            s.push_str(" You may also add, pause, resume and remove downloads; downloads are real network transfers to the user's disk.");
            if !self.access.delete {
                s.push_str(" Removing never deletes files.");
            }
        } else {
            s.push_str(" This server is read-only: it cannot add or change downloads.");
        }
        s
    }

    /// Answer one incoming message (or batch). `None` = nothing to send back (notifications,
    /// responses).
    pub async fn handle(&self, msg: Value) -> Option<Value> {
        match msg {
            Value::Array(items) if items.is_empty() => Some(error(Value::Null, INVALID_REQUEST, "empty batch")),
            Value::Array(items) => {
                let mut out = Vec::new();
                for m in items {
                    if let Some(r) = self.handle_one(m).await {
                        out.push(r);
                    }
                }
                (!out.is_empty()).then_some(Value::Array(out))
            }
            m => self.handle_one(m).await,
        }
    }

    async fn handle_one(&self, msg: Value) -> Option<Value> {
        match msg {
            Value::Object(o) => {
                let id = o.get("id").cloned();
                match (o.get("method").and_then(Value::as_str), id) {
                    (Some(method), Some(id)) => {
                        let params = o.get("params").cloned().unwrap_or(Value::Null);
                        Some(match self.request(method, params).await {
                            Ok(result) => json!({ "jsonrpc": "2.0", "id": id, "result": result }),
                            Err((code, message)) => error(id, code, message),
                        })
                    }
                    // A notification, or a response to a request we never send.
                    (Some(_), None) | (None, Some(_)) => None,
                    (None, None) => Some(error(Value::Null, INVALID_REQUEST, "not a JSON-RPC request")),
                }
            }
            _ => Some(error(Value::Null, INVALID_REQUEST, "not a JSON-RPC request")),
        }
    }

    async fn request(&self, method: &str, params: Value) -> Result<Value, (i64, String)> {
        match method {
            "initialize" => {
                let asked = params.get("protocolVersion").and_then(Value::as_str).unwrap_or("");
                let version = PROTOCOL_VERSIONS.iter().find(|v| **v == asked).unwrap_or(&PROTOCOL_VERSIONS[0]);
                Ok(json!({
                    "protocolVersion": version,
                    "capabilities": { "tools": { "listChanged": false } },
                    "serverInfo": {
                        "name": "sdm",
                        "title": "Super Download Manager",
                        "version": env!("CARGO_PKG_VERSION"),
                    },
                    "instructions": self.instructions(),
                }))
            }
            "ping" => Ok(json!({})),
            "tools/list" => Ok(json!({ "tools": tools::definitions(self.access) })),
            "tools/call" => {
                let name = params
                    .get("name")
                    .and_then(Value::as_str)
                    .ok_or((INVALID_PARAMS, "tools/call needs a tool name".to_string()))?;
                let args = match params.get("arguments") {
                    None | Some(Value::Null) => Map::new(),
                    Some(Value::Object(m)) => m.clone(),
                    Some(_) => return Err((INVALID_PARAMS, "tool arguments must be an object".into())),
                };
                match tools::call(&self.backend, self.access, name, &args).await {
                    Some(r) => Ok(tool_result(r)),
                    None => Err((INVALID_PARAMS, format!("Unknown tool: {name}"))),
                }
            }
            _ => Err((METHOD_NOT_FOUND, format!("Method not found: {method}"))),
        }
    }

    /// Serve until the client closes its end. Requests run concurrently, so a slow call
    /// doesn't hold up `ping`; answers go out as they finish.
    pub async fn run<R, W>(self: Arc<Self>, input: R, mut output: W) -> std::io::Result<()>
    where
        R: AsyncRead + Unpin,
        W: AsyncWrite + Unpin + Send + 'static,
    {
        let (tx, mut rx) = mpsc::unbounded_channel::<Value>();
        let writer = tokio::spawn(async move {
            while let Some(v) = rx.recv().await {
                let mut line = v.to_string();
                line.push('\n');
                output.write_all(line.as_bytes()).await?;
                output.flush().await?;
            }
            Ok::<_, std::io::Error>(())
        });
        let mut lines = BufReader::new(input).lines();
        while let Some(line) = lines.next_line().await? {
            if line.trim().is_empty() {
                continue;
            }
            let msg: Value = match serde_json::from_str(&line) {
                Ok(v) => v,
                Err(e) => {
                    let _ = tx.send(error(Value::Null, PARSE_ERROR, format!("invalid JSON: {e}")));
                    continue;
                }
            };
            let (me, tx) = (self.clone(), tx.clone());
            tokio::spawn(async move {
                if let Some(reply) = me.handle(msg).await {
                    let _ = tx.send(reply);
                }
            });
        }
        // Let calls still running finish and their answers go out.
        drop(tx);
        writer.await.map_err(std::io::Error::other)?
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    /// A fake service: answers from a table and records every call.
    #[derive(Default)]
    struct Fake {
        calls: Mutex<Vec<(String, Value)>>,
    }

    impl Backend for Fake {
        async fn call(&self, method: &str, params: Value) -> Result<Value, String> {
            self.calls.lock().unwrap().push((method.to_string(), params.clone()));
            match method {
                "list" => Ok(json!([
                    info(1, "queued", 10), info(2, "completed", 30), info(3, "paused", 20),
                ])),
                "get" => Ok(info(params["id"].as_i64().unwrap(), "paused", 0)),
                "pause" | "resume" | "remove" => Ok(Value::Null),
                "queues.get" => Ok(json!([{ "id": "main", "name": "Main" }, { "id": "night", "name": "Night" }])),
                "add" => Ok(info(9, "queued", 99)),
                _ => Err(format!("download {} not found", params["id"])),
            }
        }
    }

    fn info(id: i64, status: &str, created: i64) -> Value {
        json!({
            "id": id, "url": format!("https://example.test/{id}.bin"), "file_name": null, "file_path": null,
            "dest_dir": "C:\\dl", "status": status, "total": 100, "downloaded": 50, "speed": 0.0, "eta_secs": null,
            "connections": 0, "resumable": true, "error": null, "category": "General", "created_at": created,
            "completed_at": null, "source": null,
        })
    }

    async fn call(s: &Server<Fake>, name: &str, args: Value) -> Value {
        let r = s.handle(json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": { "name": name, "arguments": args } })).await;
        r.unwrap()["result"].clone()
    }

    #[tokio::test]
    async fn protocol_basics() {
        let s = Server::new(Fake::default(), Access::default());
        let init = s
            .handle(json!({ "jsonrpc": "2.0", "id": 0, "method": "initialize", "params": { "protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": { "name": "t", "version": "1" } } }))
            .await
            .unwrap();
        assert_eq!(init["result"]["protocolVersion"], "2025-06-18");
        assert_eq!(init["result"]["serverInfo"]["name"], "sdm");
        // Unknown revision: the newest we speak.
        let init = s.handle(json!({ "jsonrpc": "2.0", "id": 0, "method": "initialize", "params": { "protocolVersion": "1999-01-01" } })).await.unwrap();
        assert_eq!(init["result"]["protocolVersion"], PROTOCOL_VERSIONS[0]);
        assert!(s.handle(json!({ "jsonrpc": "2.0", "method": "notifications/initialized" })).await.is_none());
        assert_eq!(s.handle(json!({ "jsonrpc": "2.0", "id": "p", "method": "ping" })).await.unwrap()["result"], json!({}));
        let r = s.handle(json!({ "jsonrpc": "2.0", "id": 5, "method": "resources/list" })).await.unwrap();
        assert_eq!(r["error"]["code"], METHOD_NOT_FOUND);
        let r = s.handle(json!({ "jsonrpc": "2.0", "id": 6, "method": "tools/call", "params": { "name": "format_disk" } })).await.unwrap();
        assert_eq!(r["error"]["code"], INVALID_PARAMS);
        // Batches answer every request in them.
        let r = s.handle(json!([{ "jsonrpc": "2.0", "id": 1, "method": "ping" }, { "jsonrpc": "2.0", "method": "x" }])).await.unwrap();
        assert_eq!(r.as_array().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn read_only_refuses_writes_without_calling_the_service() {
        let s = Server::new(Fake::default(), Access::default());
        let r = call(&s, "add_download", json!({ "url": "https://example.test/a.zip" })).await;
        assert_eq!(r["isError"], true);
        assert!(r["content"][0]["text"].as_str().unwrap().contains("--allow-write"));
        let r = call(&s, "remove_download", json!({ "id": 1 })).await;
        assert_eq!(r["isError"], true);
        assert!(s.backend.calls.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn list_filters_sorts_and_limits() {
        let s = Server::new(Fake::default(), Access::default());
        let r = call(&s, "list_downloads", json!({})).await;
        let ids: Vec<i64> = r["structuredContent"]["downloads"].as_array().unwrap().iter().map(|d| d["id"].as_i64().unwrap()).collect();
        assert_eq!(ids, [2, 3, 1], "newest first");
        assert_eq!(r["structuredContent"]["downloads"][0]["progress_percent"], 50.0);
        let r = call(&s, "list_downloads", json!({ "status": "active" })).await;
        assert_eq!(r["structuredContent"]["total"], 1);
        let r = call(&s, "list_downloads", json!({ "limit": 1 })).await;
        assert_eq!((r["structuredContent"]["total"].as_u64(), r["structuredContent"]["returned"].as_u64()), (Some(3), Some(1)));
        let r = call(&s, "list_downloads", json!({ "status": "sleeping" })).await;
        assert_eq!(r["isError"], true);
        let r = call(&s, "list_downloads", json!({ "queue": "nope" })).await;
        assert!(r["content"][0]["text"].as_str().unwrap().contains("main (Main)"));
        // Service errors come back as tool errors with the service's message.
        let r = call(&s, "get_download", json!({ "id": 77 })).await;
        assert_eq!((r["isError"].as_bool(), r["content"][0]["text"].as_str()), (Some(true), Some("download 77 not found")));
    }

    #[tokio::test]
    async fn writes_and_the_delete_guard() {
        let s = Server::new(Fake::default(), Access { write: true, delete: false });
        let r = call(&s, "add_download", json!({ "url": "https://example.test/a.zip", "queue": "night", "start": false })).await;
        assert_eq!(r["structuredContent"]["download"]["id"], 9);
        let r = call(&s, "add_download", json!({ "url": "file:///C:/Windows/win.ini" })).await;
        assert_eq!(r["isError"], true);
        let r = call(&s, "remove_download", json!({ "id": 3, "delete_files": true })).await;
        assert_eq!(r["isError"], true);
        let r = call(&s, "remove_download", json!({ "id": 3 })).await;
        assert_eq!(r["structuredContent"], json!({ "removed": 3, "files_deleted": false }));
        let calls = s.backend.calls.lock().unwrap();
        let add = &calls.iter().find(|(m, _)| m == "add").unwrap().1;
        assert_eq!((add["queue"].as_str(), add["start"].as_bool(), add["source"].as_str()), (Some("night"), Some(false), Some("mcp")));
        let removes: Vec<&Value> = calls.iter().filter(|(m, _)| m == "remove").map(|(_, p)| p).collect();
        assert_eq!(removes, [&json!({ "id": 3, "delete_files": false })], "the refused delete never reached the service");
    }

    #[tokio::test]
    async fn stdio_loop() {
        let s = Arc::new(Server::new(Fake::default(), Access::default()));
        let input = b"{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"ping\"}\n\nnot json\n{\"jsonrpc\":\"2.0\",\"method\":\"notifications/initialized\"}\n";
        let (w, mut r) = tokio::io::duplex(1 << 16);
        s.run(&input[..], w).await.unwrap();
        let mut out = String::new();
        tokio::io::AsyncReadExt::read_to_string(&mut r, &mut out).await.unwrap();
        let replies: Vec<Value> = out.lines().map(|l| serde_json::from_str(l).unwrap()).collect();
        assert_eq!(replies.len(), 2, "{out}");
        assert!(replies.iter().any(|v| v["id"] == 1 && v["result"] == json!({})));
        assert!(replies.iter().any(|v| v["error"]["code"] == PARSE_ERROR));
    }
}
