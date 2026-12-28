//! End to end: the service's real JSON-RPC dispatch (`sdm_service::rpc`) with a real
//! `Manager` on a private pipe and data folder, driven through the `sdm-mcp` executable
//! over stdio the way an MCP client does.

use sdm_service::rpc;

use sdm_core::{Manager, Store};
use sdm_proto::{AddRequest, PROTOCOL_VERSION, Settings, Status};
use sdm_testserver::{Server, expected};
use serde_json::{Value, json};
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, Lines};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};

const READ_TOOLS: [&str; 4] = ["list_downloads", "get_download", "search_downloads", "service_status"];

/// A service on a pipe of its own: `sdm-mcp` finds it through `USERNAME`, as the real one.
struct Service {
    manager: Arc<Manager>,
    user: String,
    dl: PathBuf,
    _dir: tempfile::TempDir,
}

/// Time plus a counter: tests run in parallel threads and two could read the same clock
/// tick, and the second couldn't create its pipe.
fn unique_user() -> String {
    static N: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let n = N.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
    format!("sdmmcptest{}x{nanos}x{n}", std::process::id())
}

async fn start_service() -> Service {
    let dir = tempfile::tempdir().unwrap();
    let dl = dir.path().join("dl");
    std::fs::create_dir_all(&dl).unwrap();
    let manager = Manager::new(Store::open(&dir.path().join("sdm.db")).unwrap()).unwrap();
    manager
        .set_settings(Settings {
            download_dir: dl.to_string_lossy().into_owned(),
            use_category_folders: false,
            ..Settings::default()
        })
        .unwrap();
    manager.start();
    let user = unique_user();
    let listener = sdm_ipc::Listener::bind(&format!(r"\\.\pipe\sdm.v{PROTOCOL_VERSION}.{user}")).unwrap();
    let (quit, quit_rx) = tokio::sync::mpsc::unbounded_channel();
    std::mem::forget(quit_rx);
    tokio::spawn(sdm_ipc::serve(listener, Arc::new(rpc::Service::new(manager.clone(), quit))));
    Service { manager, user, dl, _dir: dir }
}

/// `sdm-mcp` as a child process with piped stdio.
struct Mcp {
    _child: Child,
    stdin: ChildStdin,
    out: Lines<BufReader<ChildStdout>>,
    next_id: i64,
}

impl Mcp {
    fn spawn(user: &str, args: &[&str], env: &[(&str, &str)]) -> Mcp {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_sdm-mcp"));
        cmd.args(args)
            .env("USERNAME", user)
            .env_remove("SDM_MCP_ALLOW_WRITE")
            .env_remove("SDM_MCP_ALLOW_DELETE")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true);
        for (k, v) in env {
            cmd.env(k, v);
        }
        let mut child = cmd.spawn().expect("start sdm-mcp");
        let stdin = child.stdin.take().unwrap();
        let out = BufReader::new(child.stdout.take().unwrap()).lines();
        Mcp { _child: child, stdin, out, next_id: 1 }
    }

    async fn send(&mut self, msg: Value) {
        let mut line = msg.to_string();
        line.push('\n');
        self.stdin.write_all(line.as_bytes()).await.unwrap();
        self.stdin.flush().await.unwrap();
    }

    async fn request(&mut self, method: &str, params: Value) -> Value {
        let id = self.next_id;
        self.next_id += 1;
        self.send(json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params })).await;
        loop {
            let line = tokio::time::timeout(Duration::from_secs(30), self.out.next_line())
                .await
                .expect("sdm-mcp answers in time")
                .unwrap()
                .expect("sdm-mcp still running");
            let v: Value = serde_json::from_str(&line).unwrap_or_else(|e| panic!("stdout must carry only JSON-RPC ({e}): {line}"));
            if v["id"] == id {
                return v;
            }
        }
    }

    async fn initialize(&mut self) -> Value {
        let r = self
            .request(
                "initialize",
                json!({ "protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": { "name": "test", "version": "1" } }),
            )
            .await;
        self.send(json!({ "jsonrpc": "2.0", "method": "notifications/initialized" })).await;
        r["result"].clone()
    }

    async fn tool_names(&mut self) -> Vec<String> {
        let r = self.request("tools/list", json!({})).await;
        r["result"]["tools"].as_array().unwrap().iter().map(|t| t["name"].as_str().unwrap().to_string()).collect()
    }

    async fn tools(&mut self) -> Vec<Value> {
        self.request("tools/list", json!({})).await["result"]["tools"].as_array().unwrap().clone()
    }

    /// A tool call that must succeed; returns its structured result.
    async fn ok(&mut self, name: &str, args: Value) -> Value {
        let r = self.call(name, args.clone()).await;
        assert_eq!(r["isError"], false, "{name} {args}: {r}");
        assert_eq!(serde_json::from_str::<Value>(r["content"][0]["text"].as_str().unwrap()).unwrap(), r["structuredContent"]);
        r["structuredContent"].clone()
    }

    /// A tool call that must fail; returns the error text.
    async fn err(&mut self, name: &str, args: Value) -> String {
        let r = self.call(name, args.clone()).await;
        assert_eq!(r["isError"], true, "{name} {args}: {r}");
        r["content"][0]["text"].as_str().unwrap().to_string()
    }

    async fn call(&mut self, name: &str, args: Value) -> Value {
        let r = self.request("tools/call", json!({ "name": name, "arguments": args })).await;
        assert!(r.get("error").is_none(), "{r}");
        r["result"].clone()
    }

    async fn wait_status(&mut self, id: i64, want: &str) -> Value {
        for _ in 0..300 {
            let d = self.ok("get_download", json!({ "id": id })).await["download"].clone();
            if d["status"] == want {
                return d;
            }
            assert_ne!(d["status"], "failed", "{d}");
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        panic!("download {id} never became {want}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn read_only_by_default() {
    let web = Server::start().await;
    let svc = start_service().await;
    let id = svc
        .manager
        .add(AddRequest {
            url: web.url("/f/4096"),
            file_name: Some("report.pdf".into()),
            start: false,
            headers: vec![("Cookie".into(), "session=secret".into()), ("X-Test".into(), "1".into())],
            ..Default::default()
        })
        .unwrap()
        .id;

    let mut mcp = Mcp::spawn(&svc.user, &[], &[]);
    let init = mcp.initialize().await;
    assert_eq!(init["protocolVersion"], "2025-06-18");
    assert_eq!(init["serverInfo"]["name"], "sdm");
    assert!(init["capabilities"]["tools"].is_object());
    assert!(init["instructions"].as_str().unwrap().contains("read-only"));
    assert_eq!(mcp.request("ping", json!({})).await["result"], json!({}));

    // Only the read tools exist.
    assert_eq!(mcp.tool_names().await, READ_TOOLS);

    let list = mcp.ok("list_downloads", json!({})).await;
    assert_eq!(list["total"], 1);
    assert_eq!(list["downloads"][0]["id"], id);
    assert_eq!(list["downloads"][0]["status"], "paused");
    assert_eq!(mcp.ok("list_downloads", json!({ "status": "completed" })).await["total"], 0);
    assert_eq!(mcp.ok("list_downloads", json!({ "queue": "main" })).await["total"], 1);

    let one = mcp.ok("get_download", json!({ "id": id })).await;
    assert_eq!(one["download"]["file_name"], "report.pdf");
    let headers = one["headers"].as_array().unwrap();
    assert!(headers.contains(&json!({ "name": "Cookie", "value": "(hidden)" })), "{headers:?}");
    assert!(headers.contains(&json!({ "name": "X-Test", "value": "1" })), "{headers:?}");

    assert_eq!(mcp.ok("search_downloads", json!({ "query": "report ext:pdf status:paused" })).await["returned"], 1);
    assert_eq!(mcp.ok("search_downloads", json!({ "query": "ext:iso" })).await["returned"], 0);

    let st = mcp.ok("service_status", json!({})).await;
    assert!(st["app_version"].is_string(), "{st}");
    assert_eq!(st["by_status"]["paused"], 1);
    assert_eq!(st["queues"][0]["id"], "main");
    assert_eq!(st["mcp_access"]["add_pause_resume_remove"], false);

    // Writes are refused and never reach the service.
    assert!(mcp.err("add_download", json!({ "url": web.url("/f/10") })).await.contains("--allow-write"));
    assert!(mcp.err("remove_download", json!({ "id": id })).await.contains("--allow-write"));
    assert!(mcp.err("pause_download", json!({ "id": id })).await.contains("--allow-write"));
    assert_eq!(svc.manager.list().len(), 1);

    // The service's own message comes back as a tool error.
    assert!(mcp.err("get_download", json!({ "id": 987654 })).await.contains("not found"));
    assert!(mcp.err("get_download", json!({})).await.contains("missing id"));
    // An unknown tool is a protocol error.
    let r = mcp.request("tools/call", json!({ "name": "format_disk", "arguments": {} })).await;
    assert_eq!(r["error"]["code"], -32602);
}

#[tokio::test(flavor = "multi_thread")]
async fn write_tools_with_allow_write() {
    let web = Server::start().await;
    let svc = start_service().await;
    let mut mcp = Mcp::spawn(&svc.user, &["--allow-write"], &[]);
    mcp.initialize().await;
    let tools = mcp.tools().await;
    let names: Vec<&str> = tools.iter().map(|t| t["name"].as_str().unwrap()).collect();
    assert_eq!(names.len(), 8, "{names:?}");
    for w in ["add_download", "pause_download", "resume_download", "remove_download"] {
        assert!(names.contains(&w), "{w}");
    }
    let remove = tools.iter().find(|t| t["name"] == "remove_download").unwrap();
    assert!(remove["inputSchema"]["properties"].get("delete_files").is_none(), "no delete without --allow-delete");

    // Add and let it finish.
    const SIZE: u64 = 1 << 20;
    let added = mcp.ok("add_download", json!({ "url": web.url(&format!("/f/{SIZE}?cd=data.bin")), "queue": "Main" })).await;
    let id = added["download"]["id"].as_i64().unwrap();
    assert_eq!(svc.manager.get(id).unwrap().source.as_deref(), Some("mcp"));
    let done = mcp.wait_status(id, "completed").await;
    let path = PathBuf::from(done["file_path"].as_str().unwrap());
    assert!(path.starts_with(&svc.dl), "{path:?}");
    assert_eq!(std::fs::read(&path).unwrap(), expected(web.seed(), SIZE));
    assert_eq!(done["progress_percent"], 100.0);

    // Paused add, resume, pause.
    let slow = mcp
        .ok("add_download", json!({ "url": web.url("/f/8388608?cd=slow.bin&throttle=65536"), "start": false, "name": "renamed.bin" }))
        .await;
    let slow_id = slow["download"]["id"].as_i64().unwrap();
    assert_eq!(slow["download"]["status"], "paused");
    assert_eq!(slow["download"]["file_name"], "renamed.bin");
    let r = mcp.ok("resume_download", json!({ "id": slow_id })).await;
    assert!(matches!(r["download"]["status"].as_str(), Some("queued" | "downloading")), "{r}");
    let r = mcp.ok("pause_download", json!({ "id": slow_id })).await;
    assert_eq!(r["download"]["status"], "paused");
    assert_eq!(svc.manager.get(slow_id).unwrap().status, Status::Paused);

    // Bad input is a tool error the agent can fix.
    assert!(mcp.err("add_download", json!({ "url": "file:///C:/Windows/win.ini" })).await.contains("http"));
    assert!(mcp.err("add_download", json!({ "url": web.url("/f/1"), "queue": "nope" })).await.contains("no queue"));

    // Removing keeps the file; asking to delete is refused without --allow-delete.
    assert!(mcp.err("remove_download", json!({ "id": id, "delete_files": true })).await.contains("--allow-delete"));
    assert!(svc.manager.get(id).is_ok(), "a refused remove changes nothing");
    let r = mcp.ok("remove_download", json!({ "id": id })).await;
    assert_eq!(r, json!({ "removed": id, "files_deleted": false }));
    assert!(svc.manager.get(id).is_err());
    assert!(path.exists(), "the file stays on disk");
}

#[tokio::test(flavor = "multi_thread")]
async fn delete_needs_allow_delete_too() {
    let web = Server::start().await;
    let svc = start_service().await;
    // Writing allowed through the environment, deleting through the flag.
    let mut mcp = Mcp::spawn(&svc.user, &["--allow-delete"], &[("SDM_MCP_ALLOW_WRITE", "1")]);
    mcp.initialize().await;
    let tools = mcp.tools().await;
    let remove = tools.iter().find(|t| t["name"] == "remove_download").expect("write tools listed");
    assert!(remove["inputSchema"]["properties"]["delete_files"].is_object());
    assert_eq!(remove["annotations"]["destructiveHint"], true);

    let id = mcp.ok("add_download", json!({ "url": web.url("/f/65536?cd=gone.bin") })).await["download"]["id"].as_i64().unwrap();
    let done = mcp.wait_status(id, "completed").await;
    let path = PathBuf::from(done["file_path"].as_str().unwrap());
    assert!(path.exists());
    let r = mcp.ok("remove_download", json!({ "id": id, "delete_files": true })).await;
    assert_eq!(r["files_deleted"], true);
    assert!(!path.exists());

    // --allow-delete alone (no write) offers no write tools at all.
    let mut ro = Mcp::spawn(&svc.user, &["--allow-delete"], &[]);
    ro.initialize().await;
    assert_eq!(ro.tool_names().await, READ_TOOLS);
}

#[tokio::test(flavor = "multi_thread")]
async fn service_not_running() {
    // Nobody serves this user's pipe.
    let mut mcp = Mcp::spawn(&unique_user(), &[], &[]);
    mcp.initialize().await;
    assert_eq!(mcp.tool_names().await, READ_TOOLS);
    let msg = mcp.err("list_downloads", json!({})).await;
    assert!(msg.contains("isn't running") && msg.contains("--launch-service"), "{msg}");
    let msg = mcp.err("service_status", json!({})).await;
    assert!(msg.contains("isn't running"), "{msg}");
}
