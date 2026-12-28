//! `sdm-mcp` — a Model Context Protocol server (stdio) for Super Download Manager.
//!
//! An MCP client (Claude Code, Claude Desktop, an IDE agent, …) starts it and talks
//! JSON-RPC on stdin/stdout; it forwards to the running `sdm` service over the local pipe.
//!
//!   sdm-mcp [--allow-write] [--allow-delete] [--launch-service]
//!
//! Read-only unless the user passes `--allow-write` (or sets `SDM_MCP_ALLOW_WRITE=1`).
//! See docs/MCP.md.

mod backend;
mod server;
mod tools;

use std::sync::Arc;

const HELP: &str = "\
sdm-mcp: MCP server (stdio) for Super Download Manager

Lets AI agents list, search and inspect downloads. Read-only by default.

Usage: sdm-mcp [OPTIONS]

Options:
  --allow-write     Also offer add_download, pause_download, resume_download and
                    remove_download (env SDM_MCP_ALLOW_WRITE=1)
  --allow-delete    Let remove_download delete files from disk when asked with
                    delete_files: true; needs --allow-write (env SDM_MCP_ALLOW_DELETE=1)
  --launch-service  Start sdm.exe (next to this program) when it isn't running
  -h, --help        Show this help
  -V, --version     Show the version

Example (Claude Code):
  claude mcp add sdm -- \"%LOCALAPPDATA%\\Programs\\SuperDownloadManager\\sdm-mcp.exe\"
";

fn env_flag(name: &str) -> bool {
    std::env::var(name).is_ok_and(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "1" | "true" | "yes" | "on"))
}

fn main() {
    let mut access = tools::Access { write: env_flag("SDM_MCP_ALLOW_WRITE"), delete: env_flag("SDM_MCP_ALLOW_DELETE") };
    let mut launch = false;
    for arg in std::env::args().skip(1) {
        match arg.as_str() {
            "--allow-write" => access.write = true,
            "--allow-delete" => access.delete = true,
            "--launch-service" => launch = true,
            "-h" | "--help" => {
                print!("{HELP}");
                return;
            }
            "-V" | "--version" => {
                println!("sdm-mcp {}", env!("CARGO_PKG_VERSION"));
                return;
            }
            other => {
                eprintln!("sdm-mcp: unknown option '{other}'\n\n{HELP}");
                std::process::exit(2);
            }
        }
    }
    // stdout carries the protocol; notes go to stderr (MCP clients log it).
    if access.delete && !access.write {
        eprintln!("sdm-mcp: --allow-delete has no effect without --allow-write");
        access.delete = false;
    }
    eprintln!(
        "sdm-mcp {}: {}",
        env!("CARGO_PKG_VERSION"),
        match (access.write, access.delete) {
            (false, _) => "read-only",
            (true, false) => "read + write (files are never deleted)",
            (true, true) => "read + write + delete files",
        }
    );

    let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().expect("tokio runtime");
    let server = Arc::new(server::Server::new(backend::Ipc { launch }, access));
    if let Err(e) = rt.block_on(server.run(tokio::io::stdin(), tokio::io::stdout())) {
        eprintln!("sdm-mcp: {e}");
        std::process::exit(1);
    }
}
