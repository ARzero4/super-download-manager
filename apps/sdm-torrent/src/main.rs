//! `sdm-torrent.exe`: SDM's BitTorrent sidecar.
//!
//! Usage: `sdm-torrent --data-dir <folder>`
//!
//! Owns one libtorrent session. Speaks newline-delimited JSON on stdin/stdout (see
//! `sdm_torrent::protocol`); diagnostics go to stderr. Resume data and the session
//! state live in the data folder. Exits cleanly when stdin closes.

#[cfg(sdm_libtorrent)]
mod engine;
#[cfg(sdm_libtorrent)]
mod ffi;
#[allow(dead_code)]
mod settings;

use sdm_torrent::protocol::*;
use std::io::{BufRead, Write};
use std::path::PathBuf;

/// Writes protocol messages to stdout, one per line.
pub struct Out;

impl Out {
    fn send(&self, m: &Message) {
        let mut line = match serde_json::to_string(m) {
            Ok(l) => l,
            Err(e) => {
                eprintln!("could not encode a message: {e}");
                return;
            }
        };
        line.push('\n');
        let mut o = std::io::stdout().lock();
        // If the parent is gone there is nobody to tell; stdin will close too.
        let _ = o.write_all(line.as_bytes());
        let _ = o.flush();
    }

    pub fn respond(&self, id: u64, r: Result<serde_json::Value, WireError>) {
        let resp = match r {
            Ok(v) => Response {
                id,
                result: Some(v),
                error: None,
            },
            Err(e) => Response {
                id,
                result: None,
                error: Some(e),
            },
        };
        self.send(&Message::Response(resp));
    }

    pub fn event(&self, e: Event) {
        self.send(&Message::Event(e));
    }
}

/// Error from the C++ side: messages may start with `code: ` (see lt_bridge.cpp).
pub fn wire_error(default: ErrorCode, e: impl std::fmt::Display) -> WireError {
    let msg = e.to_string();
    let codes = [
        ("not_found: ", ErrorCode::NotFound),
        ("duplicate: ", ErrorCode::Duplicate),
        ("invalid_torrent: ", ErrorCode::InvalidTorrent),
        ("invalid_argument: ", ErrorCode::InvalidArgument),
        ("io: ", ErrorCode::Io),
    ];
    for (prefix, code) in codes {
        if let Some(rest) = msg.strip_prefix(prefix) {
            return WireError {
                code,
                message: rest.to_string(),
            };
        }
    }
    WireError {
        code: default,
        message: msg,
    }
}

fn data_dir_from_args() -> Option<PathBuf> {
    let mut args = std::env::args_os().skip(1);
    while let Some(a) = args.next() {
        if a == "--data-dir" {
            return args.next().map(PathBuf::from);
        }
        if a == "--version" {
            println!(
                "sdm-torrent {} (protocol {PROTOCOL_VERSION})",
                env!("CARGO_PKG_VERSION")
            );
            std::process::exit(0);
        }
    }
    None
}

fn main() {
    let Some(data_dir) = data_dir_from_args() else {
        eprintln!("usage: sdm-torrent --data-dir <folder>");
        std::process::exit(2);
    };
    let (tx, rx) = std::sync::mpsc::channel();
    #[cfg(sdm_libtorrent)]
    ffi::wake_on_alerts(tx.clone());
    std::thread::spawn(move || {
        let stdin = std::io::stdin();
        for line in stdin.lock().lines() {
            match line {
                Ok(l) => {
                    if tx.send(Input::Line(l)).is_err() {
                        return;
                    }
                }
                Err(_) => break,
            }
        }
        let _ = tx.send(Input::Eof);
    });
    run(data_dir, rx);
}

pub enum Input {
    Line(String),
    Eof,
    /// libtorrent has alerts waiting (see `ffi::alerts_waiting`).
    #[cfg_attr(not(sdm_libtorrent), allow(dead_code))]
    Wake,
}

/// The next request line; `None` once stdin is closed.
fn next_line(rx: &std::sync::mpsc::Receiver<Input>) -> Option<String> {
    loop {
        match rx.recv() {
            Ok(Input::Line(l)) => return Some(l),
            Ok(Input::Wake) => {}
            Ok(Input::Eof) | Err(_) => return None,
        }
    }
}

/// Wait for `start`, answer everything before it with an error.
#[cfg(sdm_libtorrent)]
fn wait_for_start(
    rx: &std::sync::mpsc::Receiver<Input>,
    out: &Out,
) -> Option<(u64, sdm_torrent::SessionSettings)> {
    while let Some(l) = next_line(rx) {
        match serde_json::from_str::<RequestEnvelope>(&l) {
            Ok(RequestEnvelope {
                id,
                request: Request::Start(s),
            }) => return Some((id, s)),
            Ok(RequestEnvelope {
                id,
                request: Request::Shutdown,
            }) => {
                out.respond(id, Ok(serde_json::Value::Null));
                return None;
            }
            Ok(env) => out.respond(
                env.id,
                Err(WireError {
                    code: ErrorCode::Unavailable,
                    message: "send `start` first".into(),
                }),
            ),
            Err(e) => eprintln!("unreadable request: {e}"),
        }
    }
    None
}

#[cfg(sdm_libtorrent)]
fn run(data_dir: PathBuf, rx: std::sync::mpsc::Receiver<Input>) {
    let out = Out;
    let Some((id, settings)) = wait_for_start(&rx, &out) else {
        return;
    };
    match engine::Engine::start(data_dir, settings, Out) {
        Ok((mut eng, info)) => {
            out.respond(
                id,
                serde_json::to_value(info).map_err(|e| wire_error(ErrorCode::Internal, e)),
            );
            eng.run(&rx);
        }
        Err(e) => {
            out.respond(id, Err(e));
        }
    }
}

/// Built without libtorrent (see build.rs): answer every request with `unavailable`.
#[cfg(not(sdm_libtorrent))]
fn run(_data_dir: PathBuf, rx: std::sync::mpsc::Receiver<Input>) {
    let out = Out;
    while let Some(l) = next_line(&rx) {
        if let Ok(env) = serde_json::from_str::<RequestEnvelope>(&l) {
            out.respond(
                env.id,
                Err(WireError {
                    code: ErrorCode::Unavailable,
                    message: "this sdm-torrent was built without libtorrent".into(),
                }),
            );
        }
    }
}
