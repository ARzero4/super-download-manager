//! The wire protocol between SDM and `sdm-torrent.exe`.
//!
//! Newline-delimited JSON over the child's stdin/stdout, one object per line, UTF-8.
//!
//! Parent → sidecar, a request:
//! ```json
//! {"id":7,"method":"pause","params":{"id":"0123…"}}
//! ```
//! Sidecar → parent, the response to request 7 (exactly one per request, in any order):
//! ```json
//! {"type":"response","id":7,"result":null}
//! {"type":"response","id":7,"error":{"code":"not_found","message":"no such torrent"}}
//! ```
//! Sidecar → parent, a pushed event (no id):
//! ```json
//! {"type":"event","event":"finished","id":"0123…"}
//! ```
//! The first request must be `start`: it carries the session settings (so that, for
//! example, the adapter binding is in force before any torrent connects) and the answer
//! lists the torrents restored from the previous run. When stdin closes (or after a
//! `shutdown` request) the sidecar saves resume data and the session state, then exits
//! with code 0.
//! Diagnostics go to stderr, never stdout.

use crate::types::*;
use serde::{Deserialize, Serialize};
use std::net::SocketAddr;

/// Bump when a change would break an older parent or sidecar.
pub const PROTOCOL_VERSION: u32 = 1;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RequestEnvelope {
    pub id: u64,
    #[serde(flatten)]
    pub request: Request,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "method", content = "params", rename_all = "snake_case")]
pub enum Request {
    /// → [`StartInfo`]. Must be the first request; creates the session and restores the
    /// torrents saved in the data folder.
    Start(SessionSettings),
    /// → `null`
    ApplySettings(SessionSettings),
    /// → [`AddedTorrent`]
    AddTorrent(AddTorrent),
    /// → `null`
    Remove { id: TorrentId, delete_files: bool },
    /// → `null`
    Pause { id: TorrentId },
    /// → `null`. Also clears a "seeding stopped by the rules" mark.
    Resume { id: TorrentId },
    /// → `null`
    SetFilePriorities {
        id: TorrentId,
        priorities: Vec<FilePriority>,
    },
    /// → `null`
    SetStreaming {
        id: TorrentId,
        sequential: bool,
        first_last_pieces_first: bool,
    },
    /// → `null`. This torrent's own seeding rules (`None`: follow the session's). Stops
    /// seeding now if the new rules say so, or seeds again if they no longer stop it.
    SetSeeding {
        id: TorrentId,
        seeding: Option<SeedingRules>,
    },
    /// → `null`. Trackers the user adds (also to private torrents: their own choice), each
    /// in a tier of its own after the existing ones. Ones already there are skipped.
    AddTrackers { id: TorrentId, urls: Vec<String> },
    /// → `u32`, how many were removed. Refused for a private torrent.
    RemoveTrackers { id: TorrentId, urls: Vec<String> },
    /// → `null`. HTTP mirrors added as web seeds.
    AddWebSeeds { id: TorrentId, urls: Vec<String> },
    /// → `null`
    ConnectPeer { id: TorrentId, addr: SocketAddr },
    /// → `null`
    ForceRecheck { id: TorrentId },
    /// → `null`. The user moved the files to `path`: use that folder from now on (no file
    /// is moved). Follow with `ForceRecheck` to check what is there.
    SetSavePath { id: TorrentId, path: std::path::PathBuf },
    /// → `null`
    ForceReannounce { id: TorrentId },
    /// → `Vec<TorrentStatus>`: one torrent, or all of them when `id` is `None`.
    /// `detail` adds files, trackers, web seeds and the peer summary.
    Status { id: Option<TorrentId>, detail: bool },
    /// → `Vec<PeerInfo>`
    Peers { id: TorrentId },
    /// → `Vec<(u64, u64)>`: byte ranges `[from, to)` of one file (by index) that are
    /// downloaded and hash-checked, relative to the file's start (for playing it while it
    /// downloads).
    ReadableRanges { id: TorrentId, file: u32 },
    /// → [`SessionStatus`]
    SessionStatus,
    /// → [`EngineStats`]: libtorrent's session counters whose names start with one of
    /// `prefixes` (all when empty), and the settings changed with `Tune`.
    Stats { prefixes: Vec<String> },
    /// → `Vec<RawSetting>`: set libtorrent settings by name (for measuring), or put the
    /// `reset` ones back. Not saved: gone when the engine restarts. Returns the values in
    /// force for every name touched.
    Tune { set: Vec<RawSetting>, reset: Vec<String> },
    /// → [`CreatedTorrent`]
    CreateTorrent(CreateTorrent),
    /// → `null`, once resume data for every torrent that changed is on disk.
    SaveResume,
    /// → `Option<PieceLayout>` (`null` until the metadata is known): pieces, files and
    /// HTTP mirrors, for SDM's own HTTP engine (docs/SPEED_PLAN.md S-1).
    PieceInfo { id: TorrentId },
    /// → [`WantedPieces`], at most `max` of each kind.
    WantedPieces { id: TorrentId, max: u32 },
    /// → [`PieceVerdict`], once libtorrent has hash-checked the piece (or after 30 s).
    /// `data` is the whole piece (base64 on the wire).
    AddPiece {
        id: TorrentId,
        piece: u32,
        #[serde(with = "crate::b64")]
        data: Vec<u8>,
    },
    /// → `null`, then the sidecar saves its state and exits.
    Shutdown,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Message {
    Response(Response),
    Event(Event),
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Response {
    pub id: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result: Option<serde_json::Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<WireError>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WireError {
    pub code: ErrorCode,
    pub message: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ErrorCode {
    NotFound,
    Duplicate,
    InvalidTorrent,
    InvalidArgument,
    Io,
    Unavailable,
    Internal,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "event", rename_all = "snake_case")]
pub enum Event {
    /// A torrent from the previous run was loaded from resume data.
    Restored {
        id: TorrentId,
        name: String,
    },
    MetadataReceived {
        id: TorrentId,
        name: String,
        private: bool,
        files: Vec<FileEntry>,
    },
    StateChanged {
        id: TorrentId,
        state: TorrentState,
    },
    /// Every wanted piece is downloaded and checked, written to disk and the files
    /// closed: post-processing (extract, scan, move) can start.
    Finished {
        id: TorrentId,
    },
    SeedingStopped {
        id: TorrentId,
        reason: SeedingStopReason,
    },
    Removed {
        id: TorrentId,
    },
    TorrentError {
        id: TorrentId,
        message: String,
    },
    /// A bad piece (hash mismatch); the piece is downloaded again.
    HashFailed {
        id: TorrentId,
        piece: u32,
    },
    /// Periodic snapshot of the torrents that changed (no files/trackers).
    Status {
        torrents: Vec<TorrentStatus>,
    },
    Listening {
        addr: String,
        tcp: bool,
    },
    ListenFailed {
        addr: String,
        message: String,
    },
    PortMapped {
        external_port: u16,
        protocol: String,
    },
    PortMapFailed {
        message: String,
    },
    /// Something the user may want to see in a log.
    Log {
        message: String,
    },
}

/// The answer to `start`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StartInfo {
    pub protocol: u32,
    /// The sidecar's version.
    pub version: String,
    /// The torrent engine, e.g. `libtorrent 2.1.3.0`.
    pub engine: String,
    /// Torrents restored from the data folder.
    pub torrents: Vec<TorrentId>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn request_wire_shape() {
        let r = RequestEnvelope {
            id: 3,
            request: Request::Pause {
                id: TorrentId("ab".into()),
            },
        };
        let s = serde_json::to_string(&r).unwrap();
        assert_eq!(s, r#"{"id":3,"method":"pause","params":{"id":"ab"}}"#);
        assert_eq!(serde_json::from_str::<RequestEnvelope>(&s).unwrap(), r);

        let r = RequestEnvelope {
            id: 4,
            request: Request::SessionStatus,
        };
        let s = serde_json::to_string(&r).unwrap();
        assert_eq!(s, r#"{"id":4,"method":"session_status"}"#);
        assert_eq!(serde_json::from_str::<RequestEnvelope>(&s).unwrap(), r);

        let add = AddTorrent {
            source: TorrentSource::File(vec![1, 2, 255]),
            ..Default::default()
        };
        let r = RequestEnvelope {
            id: 5,
            request: Request::AddTorrent(add),
        };
        let s = serde_json::to_string(&r).unwrap();
        assert!(s.contains(r#""source":{"file":"AQL/"}"#), "{s}");
        assert_eq!(serde_json::from_str::<RequestEnvelope>(&s).unwrap(), r);
    }

    #[test]
    fn message_wire_shape() {
        let m = Message::Event(Event::Finished {
            id: TorrentId("ab".into()),
        });
        assert_eq!(
            serde_json::to_string(&m).unwrap(),
            r#"{"type":"event","event":"finished","id":"ab"}"#
        );
        let m = Message::Response(Response {
            id: 1,
            result: Some(serde_json::Value::Null),
            error: None,
        });
        let s = serde_json::to_string(&m).unwrap();
        assert_eq!(s, r#"{"type":"response","id":1,"result":null}"#);
        // `result: null` reads back as `None`; no error means success.
        let back: Message = serde_json::from_str(&s).unwrap();
        let Message::Response(r) = back else { panic!() };
        assert!(r.error.is_none());
    }

    #[test]
    fn piece_requests_wire_shape() {
        let r = RequestEnvelope {
            id: 9,
            request: Request::AddPiece {
                id: TorrentId("ab".into()),
                piece: 3,
                data: vec![1, 2, 255],
            },
        };
        let s = serde_json::to_string(&r).unwrap();
        assert_eq!(s, r#"{"id":9,"method":"add_piece","params":{"id":"ab","piece":3,"data":"AQL/"}}"#);
        assert_eq!(serde_json::from_str::<RequestEnvelope>(&s).unwrap(), r);
        assert_eq!(serde_json::to_string(&PieceVerdict::NotNeeded).unwrap(), r#""not_needed""#);
        let l: Option<PieceLayout> = serde_json::from_str("null").unwrap();
        assert!(l.is_none(), "no metadata yet");
    }

    #[test]
    fn partial_settings_use_defaults() {
        let s: SessionSettings = serde_json::from_str(r#"{"dht":false}"#).unwrap();
        assert!(!s.dht);
        assert!(s.upnp);
        assert_eq!(s.seeding, SeedingRules::default());
    }
}
