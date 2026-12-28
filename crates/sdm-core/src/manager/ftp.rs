//! `ftp://` and `ftps://` downloads: same queue, limits, rules, progress and `finish`
//! handling as HTTP; the engine's FTP runner (`sdm_engine::ftp`) does the transfer.
//!
//! FTP servers count sessions per address, so FTP gets its own per-server permits (at most
//! [`sdm_engine::ftp::DEFAULT_PER_SERVER`] unless a site profile says otherwise, including a
//! limit learned from "421 too many connections").

use super::{Done, Manager, Record};
use sdm_engine::ftp::{DEFAULT_PER_SERVER, FtpOptions};
use sdm_engine::{DownloadOptions, Job, Limiter, ProbeInfo, Progress, SavedState};
use sdm_proto::SiteProfile;
use std::path::Path;
use std::sync::Arc;
use tokio::sync::{Semaphore, watch};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

impl Manager {
    /// Name, size and resumability of a link, for HTTP(S) and FTP(S) alike.
    pub async fn probe_url(&self, url: &str, headers: &[(String, String)]) -> sdm_engine::Result<ProbeInfo> {
        if self.network_held() {
            return Err(sdm_engine::Error::Tool(super::NET_HELD.into()));
        }
        if sdm_engine::ftp::is_ftp_url(url) {
            sdm_engine::ftp::probe(url, &self.ftp_options()).await
        } else {
            sdm_engine::probe_with(&self.client_for_url(url), url, headers, self.credentials_for(url)).await
        }
    }

    fn ftp_options(&self) -> FtpOptions {
        // Bound to the VPN adapter like the HTTP clients (kill switch included).
        FtpOptions { local_address: *self.bound_ip.read(), ..Default::default() }
    }

    fn ftp_permits(&self, url: &str, per_server: u32, profile: Option<&SiteProfile>) -> Option<Arc<Semaphore>> {
        let n = profile
            .and_then(|p| p.per_server)
            .unwrap_or_else(|| per_server.min(DEFAULT_PER_SERVER as u32));
        let host = url::Url::parse(url).ok()?.host_str()?.to_ascii_lowercase();
        let mut hosts = self.hosts.lock();
        Some(hosts.entry(format!("ftp:{host}")).or_insert_with(|| Arc::new(Semaphore::new(n.max(1) as usize))).clone())
    }

    /// Start an FTP download task (called from `start_launch`, the entry list unlocked).
    #[allow(clippy::too_many_arguments)]
    pub(super) fn spawn_ftp(
        self: &Arc<Self>,
        rec: &Record,
        profile: Option<&SiteProfile>,
        rules_probe: bool,
        max_connections: usize,
        limiters: Vec<Arc<Limiter>>,
        tx: watch::Sender<Progress>,
        cancel: CancellationToken,
    ) -> JoinHandle<()> {
        let settings = self.settings();
        let saved = rec
            .state_path
            .as_deref()
            .and_then(|p| SavedState::load(Path::new(p)).ok())
            .filter(|s| s.part_path.exists())
            .map(|mut s| {
                // The state file has no `user:password@`: the record's link has it.
                s.restore_secrets(&rec.info.url, &rec.headers);
                s
            });
        let probe_first = rules_probe && saved.is_none() && rec.info.file_path.is_none();
        let opts = DownloadOptions {
            max_connections,
            limiters,
            host_permits: self.ftp_permits(&rec.info.url, settings.max_connections_per_server, profile),
            free_space: *self.free_space.read(),
            ..Default::default()
        };
        let fopts = self.ftp_options();
        let (me, id, url) = (self.clone(), rec.info.id, rec.info.url.clone());
        tokio::spawn(async move {
            if probe_first {
                // Rules need the real name/size: ask the server first.
                let probed = tokio::select! {
                    r = sdm_engine::ftp::probe(&url, &fopts) => r.ok(),
                    _ = cancel.cancelled() => {
                        me.finish(id, Done::Paused { state: None });
                        return;
                    }
                };
                if let Some(p) = probed
                    && me.apply_probe(id, &p, true) == Some(true)
                {
                    me.finish(id, Done::Paused { state: None });
                    return;
                }
            }
            let job = match saved {
                Some(s) => Job::Resume(s),
                None => {
                    let Some(req) = me.request_for(id) else { return };
                    Job::New(req)
                }
            };
            let r = sdm_engine::ftp::run(job, opts, fopts, tx, cancel).await;
            me.finish(id, r.into());
        })
    }
}
