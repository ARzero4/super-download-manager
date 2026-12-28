//! SDM download engine: adaptive multi-connection HTTP(S) and FTP(S) downloads with crash-safe resume.

pub mod auth;
pub mod checksum;
pub mod download;
pub mod error;
pub mod fileio;
pub mod filename;
pub mod ftp;
pub mod http;
pub mod limiter;
pub mod probe;
pub mod segment;
pub mod state;

pub use download::{DownloadOptions, DownloadRequest, Job, Outcome, Phase, Progress, RequestBody, run};
pub use auth::{Auth, Credentials};
pub use error::{Error, Result};
pub use http::{ClientConfig, build_client};
pub use limiter::Limiter;
pub use probe::{ProbeInfo, probe, probe_with};
pub use segment::SegmentView;
pub use state::SavedState;
pub use reqwest;
