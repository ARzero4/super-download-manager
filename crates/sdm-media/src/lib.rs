//! SDM media: HLS and DASH streams, video pages (yt-dlp), a built-in TS → MP4 remuxer,
//! plus managed helper tools.
//!
//! Legal stance: SDM never circumvents DRM. Protected streams (SAMPLE-AES, Widevine,
//! PlayReady, FairPlay) are detected and refused with an explanation.

pub mod dash;
pub mod hls;
pub mod info;
pub mod mux;
pub mod playlist;
pub mod quality;
#[cfg(test)]
pub(crate) mod testutil;
pub mod tools;
pub mod ytdlp;

use std::path::PathBuf;

#[derive(Debug)]
pub enum MediaOutcome {
    Completed { path: PathBuf, size: u64 },
    /// Stopped by the user; rerunning the same request continues where it left off.
    Paused,
}

/// Does this URL look like an HLS playlist?
pub fn looks_like_hls(url: &str) -> bool {
    let path = url.split(['?', '#']).next().unwrap_or("").to_ascii_lowercase();
    path.ends_with(".m3u8") || path.ends_with(".m3u")
}

/// Does this URL look like a DASH manifest?
pub fn looks_like_dash(url: &str) -> bool {
    let path = url.split(['?', '#']).next().unwrap_or("").to_ascii_lowercase();
    path.ends_with(".mpd")
}
