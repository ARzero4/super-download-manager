//! Torrent pieces from HTTP mirrors through SDM's own HTTP engine (docs/SPEED_PLAN.md S-1).
//!
//! libtorrent fetches a web seed (BEP 19) over one connection, uses at most 3 per torrent,
//! none while the session is at its connection limit, and none on a local address whose
//! link has a query string. Here SDM fetches whole pieces from every HTTP mirror the torrent
//! has (its `url-list`, `ws=` links, mirrors the user added) with several ranged GETs per
//! mirror, through the same client as every other download (proxy, adapter binding, kill
//! switch) and under the same speed limits, and hands each piece to the engine, which
//! hash-checks it like one from a peer. A mirror that sends a bad piece isn't asked for
//! that piece again (the swarm or another mirror has to supply it); one that sends
//! [`BAD_PIECES_LIMIT`] is dropped. libtorrent's own web-seed connection stays on: it is
//! one connection, and pieces it is downloading count as busy here.

use super::super::Manager;
use sdm_engine::Limiter;
use sdm_engine::reqwest;
use sdm_proto::DownloadId;
use sdm_torrent::client::SidecarClient;
use sdm_torrent::{PieceFile, PieceLayout, PieceVerdict, TorrentError, TorrentId, WantedPieces};
use std::collections::HashSet;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::time::{Duration, Instant};
use tokio::task::JoinSet;
use tokio_util::sync::CancellationToken;

/// Connections per mirror at most (also bounded by the connection settings).
const MAX_PER_MIRROR: usize = 8;
/// Piece data held at once (each connection holds one piece while it fills).
const MAX_IN_FLIGHT_BYTES: u64 = 64 << 20;
/// One GET asks for this many bytes of consecutive pieces at most (at least one piece).
const JOB_BYTES: u64 = 4 << 20;
/// A mirror that sent this many bad pieces is no longer used.
const BAD_PIECES_LIMIT: usize = 3;
/// How often the fetcher looks for work when every connection is idle or busy.
const IDLE_POLL: Duration = Duration::from_millis(500);
/// How often the torrent's mirrors are read again (the user may add some).
const MIRROR_REFRESH: Duration = Duration::from_secs(5);
/// The engine is asked for wanted pieces at most this often.
const WANTED_EVERY: Duration = Duration::from_millis(250);
/// A mirror that sends nothing for this long has failed.
const READ_TIMEOUT: Duration = Duration::from_secs(30);

/// What the fetcher has done, for the row's speed and connection count.
#[derive(Default)]
pub(in crate::manager) struct FetchStats {
    /// Bytes received from mirrors.
    pub bytes: AtomicU64,
    /// Connections open now.
    pub active: AtomicUsize,
    /// Pieces from mirrors that passed the hash check.
    pub pieces: AtomicU64,
}

/// A running fetcher; dropping it stops it.
pub(in crate::manager) struct MirrorFetch {
    pub stats: Arc<FetchStats>,
    cancel: CancellationToken,
}

impl Drop for MirrorFetch {
    fn drop(&mut self) {
        self.cancel.cancel();
    }
}

/// A speed from a byte counter, smoothed over the status updates.
#[derive(Default)]
pub(in crate::manager) struct RateMeter {
    last: Option<(Instant, u64)>,
    rate: f64,
}

impl RateMeter {
    pub fn update(&mut self, total: u64) -> f64 {
        let now = Instant::now();
        match self.last {
            None => self.last = Some((now, total)),
            Some((t, b)) => {
                let dt = now.duration_since(t).as_secs_f64();
                if dt >= 0.5 {
                    let r = total.saturating_sub(b) as f64 / dt;
                    self.rate = if self.rate == 0.0 { r } else { 0.5 * self.rate + 0.5 * r };
                    self.last = Some((now, total));
                }
            }
        }
        self.rate
    }
}

struct Mirror {
    url: String,
    host: String,
    limiters: Vec<Arc<Limiter>>,
    active: usize,
    cap: usize,
    fails: u32,
    retry_at: Instant,
    /// Pieces it sent that failed the hash check: not asked for again.
    bad: HashSet<u32>,
    /// Not used any more, and why.
    off: Option<String>,
}

/// Everything a connection needs.
struct Ctx {
    m: Arc<Manager>,
    client: Arc<SidecarClient>,
    tid: TorrentId,
    layout: PieceLayout,
    stats: Arc<FetchStats>,
    per_server: u32,
}

#[derive(Debug)]
enum FetchError {
    Http(u16),
    Net(String),
    /// The server ignored the Range header.
    NoRanges,
    /// The engine is checking files: try later.
    Checking,
    /// The engine stopped.
    Gone,
}

impl std::fmt::Display for FetchError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            FetchError::Http(c) => write!(f, "HTTP {c}"),
            FetchError::Net(e) => f.write_str(e),
            FetchError::NoRanges => f.write_str("it doesn't send parts of files"),
            FetchError::Checking => f.write_str("the torrent is being checked"),
            FetchError::Gone => f.write_str("the torrent engine stopped"),
        }
    }
}

struct JobResult {
    mirror: usize,
    pieces: Vec<u32>,
    verdicts: Vec<(u32, PieceVerdict)>,
    error: Option<FetchError>,
}

impl Manager {
    /// Fetch torrent `tid`'s pieces from its HTTP mirrors until the returned handle is
    /// dropped (the row's run ended) or every wanted piece is there.
    pub(in crate::manager) fn start_mirror_fetch(self: &Arc<Self>, client: Arc<SidecarClient>, tid: TorrentId, row: DownloadId, speed_limit: Option<u64>, queue: &str) -> MirrorFetch {
        let stats = Arc::new(FetchStats::default());
        let cancel = CancellationToken::new();
        // The row's own limit and its queue's, shared with nothing else here.
        let mut limiters: Vec<Arc<Limiter>> = self.queue_limiter(queue).into_iter().collect();
        if let Some(rate) = speed_limit.filter(|r| *r > 0) {
            let l = self.download_limiters.lock().entry(row).or_insert_with(|| Arc::new(Limiter::new(rate))).clone();
            l.set_rate(rate);
            limiters.push(l);
        }
        let (me, st, c) = (self.clone(), stats.clone(), cancel.clone());
        tokio::spawn(async move {
            tokio::select! {
                _ = c.cancelled() => {}
                _ = run(me, client, tid, row, limiters, st) => {}
            }
        });
        MirrorFetch { stats, cancel }
    }
}

/// The torrent's layout, once its metadata is known; `None` if the engine stopped.
async fn layout_of(client: &SidecarClient, tid: &TorrentId) -> Option<PieceLayout> {
    loop {
        match client.piece_info(tid.clone()).await {
            Ok(Some(l)) if l.piece_length > 0 && l.num_pieces > 0 => return Some(l),
            Ok(_) => {}
            Err(TorrentError::Gone(_)) => return None,
            Err(e) => tracing::debug!(error = %e, "torrent layout not available yet"),
        }
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
}

async fn run(m: Arc<Manager>, client: Arc<SidecarClient>, tid: TorrentId, row: DownloadId, row_limiters: Vec<Arc<Limiter>>, stats: Arc<FetchStats>) {
    let Some(layout) = layout_of(&client, &tid).await else { return };
    let settings = m.settings();
    let per_mirror = (settings.max_connections.min(settings.max_connections_per_server).max(1) as usize).min(MAX_PER_MIRROR);
    // Each connection fills one piece at a time.
    let max_total = ((MAX_IN_FLIGHT_BYTES / layout.piece_length.max(1)) as usize).clamp(1, 64);
    let ctx = Arc::new(Ctx { m: m.clone(), client: client.clone(), tid: tid.clone(), layout, stats: stats.clone(), per_server: settings.max_connections_per_server });
    let mut mirrors: Vec<Mirror> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    let mut refreshed: Option<Instant> = None;
    let mut wanted: Option<(WantedPieces, Instant)> = None;
    let mut in_flight: HashSet<u32> = HashSet::new();
    let mut jobs: JoinSet<JobResult> = JoinSet::new();
    let mut said_hello = false;
    loop {
        // New mirrors (the torrent's, then any the user adds).
        if refreshed.is_none_or(|t| t.elapsed() >= MIRROR_REFRESH) {
            refreshed = Some(Instant::now());
            match client.piece_info(tid.clone()).await {
                Ok(Some(l)) => {
                    for url in l.web_seeds {
                        if seen.insert(url.clone())
                            && let Some(mirror) = new_mirror(&m, row, &url, &row_limiters, per_mirror).await
                        {
                            mirrors.push(mirror);
                        }
                    }
                }
                Ok(None) => {}
                Err(TorrentError::Gone(_)) => return,
                Err(_) => {}
            }
            if !said_hello && !mirrors.is_empty() {
                said_hello = true;
                let n = mirrors.len();
                m.activity(row, format!("Fetching pieces from {n} HTTP mirror{} with SDM's engine, up to {per_mirror} connections each", if n == 1 { "" } else { "s" }), false);
            }
        }

        // Give idle connections work.
        let now = Instant::now();
        let mut slots: Vec<usize> = Vec::new();
        for round in 0..per_mirror {
            for (i, mi) in mirrors.iter().enumerate() {
                if mi.off.is_none() && mi.retry_at <= now && mi.active + round < mi.cap {
                    slots.push(i);
                }
            }
        }
        slots.truncate(max_total.saturating_sub(jobs.len()));
        if !slots.is_empty() {
            if wanted.as_ref().is_none_or(|(_, t)| t.elapsed() >= WANTED_EVERY) {
                match client.wanted_pieces(tid.clone(), 4096).await {
                    Ok(w) => wanted = Some((w, Instant::now())),
                    Err(TorrentError::Gone(_)) => return,
                    Err(e) => tracing::debug!(error = %e, "wanted pieces"),
                }
            }
            if let Some((w, _)) = &wanted {
                if w.finished && jobs.is_empty() {
                    return;
                }
                if !w.checking {
                    assign(&ctx, w, &slots, &mut mirrors, &mut in_flight, &mut jobs);
                }
            }
        }

        // Wait for a connection to finish, or look again in a moment.
        let done = tokio::select! {
            r = jobs.join_next(), if !jobs.is_empty() => r,
            _ = tokio::time::sleep(IDLE_POLL) => None,
        };
        let Some(Ok(r)) = done else { continue };
        stats.active.fetch_sub(1, Ordering::Relaxed);
        for p in &r.pieces {
            in_flight.remove(p);
        }
        // What the engine knows changed: ask again before the next assignment.
        wanted = None;
        let mi = &mut mirrors[r.mirror];
        mi.active -= 1;
        for (p, v) in &r.verdicts {
            match v {
                PieceVerdict::Passed => {
                    stats.pieces.fetch_add(1, Ordering::Relaxed);
                }
                PieceVerdict::Failed => {
                    mi.bad.insert(*p);
                    if mi.bad.len() >= BAD_PIECES_LIMIT && mi.off.is_none() {
                        mi.off = Some("it sent bad data".into());
                        m.activity(row, format!("Stopped using mirror {}: {BAD_PIECES_LIMIT} of its pieces failed the hash check", mi.host), true);
                    } else {
                        m.activity(row, format!("Mirror {} sent a bad piece ({p}); the hash check threw it away and it comes from elsewhere", mi.host), true);
                    }
                }
                PieceVerdict::NotNeeded | PieceVerdict::Unknown => {}
            }
        }
        match r.error {
            None => mi.fails = 0,
            Some(FetchError::Gone) => return,
            Some(FetchError::Checking) => mi.retry_at = Instant::now() + Duration::from_secs(2),
            Some(FetchError::NoRanges) => {
                mi.off = Some("no ranges".into());
                m.activity(row, format!("Not using mirror {}: it doesn't send parts of files", mi.host), true);
            }
            Some(e) => {
                mi.fails += 1;
                // Too many connections: one fewer from now on.
                if matches!(e, FetchError::Http(429 | 503)) && mi.cap > 1 {
                    mi.cap -= 1;
                }
                let gone = matches!(e, FetchError::Http(401 | 403 | 404 | 410));
                if gone && mi.fails >= 3 {
                    mi.off = Some(e.to_string());
                    m.activity(row, format!("Not using mirror {}: {e}", mi.host), true);
                } else {
                    let wait = Duration::from_secs(1u64 << mi.fails.min(6)).min(Duration::from_secs(60));
                    mi.retry_at = Instant::now() + wait;
                    tracing::debug!(mirror = %mi.host, error = %e, ?wait, "mirror failed; waiting");
                }
            }
        }
    }
}

/// A mirror for `url`, or `None` when it can't be used (logged on the row).
async fn new_mirror(m: &Arc<Manager>, row: DownloadId, url: &str, row_limiters: &[Arc<Limiter>], per_mirror: usize) -> Option<Mirror> {
    let parsed = url::Url::parse(url).ok().filter(|u| matches!(u.scheme(), "http" | "https") && u.host().is_some())?;
    let host = parsed.host_str().unwrap_or_default().to_string();
    // libtorrent's SSRF rule: a link from a .torrent may not send a query string to a
    // local address (a router's or this PC's own web pages). Tests run on loopback.
    if std::env::var_os("SDM_TORRENT_LOCAL_ONLY").is_none() && local_with_query(&parsed).await {
        m.activity(row, format!("Not using mirror {host}: a local address with a query string"), true);
        return None;
    }
    let mut limiters = m.limiters_with(m.profile_for(url).as_ref());
    limiters.extend(row_limiters.iter().cloned());
    Some(Mirror { url: url.to_string(), host, limiters, active: 0, cap: per_mirror, fails: 0, retry_at: Instant::now(), bad: HashSet::new(), off: None })
}

/// Whether `u` has a query string and names (or resolves to) a non-public address.
async fn local_with_query(u: &url::Url) -> bool {
    if u.query().is_none() {
        return false;
    }
    let ips: Vec<std::net::IpAddr> = match u.host() {
        Some(url::Host::Ipv4(a)) => vec![a.into()],
        Some(url::Host::Ipv6(a)) => vec![a.into()],
        Some(url::Host::Domain(d)) => {
            let port = u.port_or_known_default().unwrap_or(80);
            match tokio::time::timeout(Duration::from_secs(4), tokio::net::lookup_host((d, port))).await {
                Ok(Ok(a)) => a.map(|a| a.ip()).collect(),
                _ => Vec::new(),
            }
        }
        None => Vec::new(),
    };
    ips.into_iter().any(|ip| !super::is_public_ip(ip))
}

/// Hand out work: for each slot (a mirror with a free connection), a run of consecutive
/// pieces nobody is fetching; when none is left, single pieces peers are still on.
fn assign(ctx: &Arc<Ctx>, w: &WantedPieces, slots: &[usize], mirrors: &mut [Mirror], in_flight: &mut HashSet<u32>, jobs: &mut JoinSet<JobResult>) {
    let free: HashSet<u32> = w.free.iter().copied().filter(|p| !in_flight.contains(p)).collect();
    let plen = ctx.layout.piece_length.max(1);
    // Split what's left between the free connections, up to JOB_BYTES each.
    let per_job = (JOB_BYTES / plen).max(1).min((free.len() as u64).div_ceil(slots.len().max(1) as u64).max(1)) as u32;
    for &mi in slots {
        let bad = &mirrors[mi].bad;
        let pick = |list: &[u32], in_flight: &HashSet<u32>| list.iter().copied().find(|p| !in_flight.contains(p) && !bad.contains(p));
        let (first, end_game) = match pick(&w.free, in_flight) {
            Some(p) => (p, false),
            None => match pick(&w.busy, in_flight) {
                Some(p) => (p, true),
                None => continue,
            },
        };
        let mut pieces = vec![first];
        if !end_game {
            let mut next = first + 1;
            while (pieces.len() as u32) < per_job && free.contains(&next) && !in_flight.contains(&next) && !bad.contains(&next) {
                pieces.push(next);
                next += 1;
            }
        }
        in_flight.extend(pieces.iter().copied());
        let mirror = &mut mirrors[mi];
        mirror.active += 1;
        ctx.stats.active.fetch_add(1, Ordering::Relaxed);
        let (ctx, url, limiters) = (ctx.clone(), mirror.url.clone(), mirror.limiters.clone());
        jobs.spawn(async move {
            let (verdicts, error) = fetch_run(&ctx, &url, &limiters, &pieces).await;
            JobResult { mirror: mi, pieces, verdicts, error }
        });
    }
}

/// The link of file `f` on mirror `base` (BEP 19): a link ending in `/` is a folder that
/// holds the torrent's files by their paths (a multi-file torrent's start with its name);
/// otherwise a single-file torrent's link is the file itself, and a multi-file torrent's is
/// taken as a folder anyway (as libtorrent does). A query string stays at the end.
pub(super) fn file_url(base: &str, layout: &PieceLayout, f: &PieceFile) -> Option<String> {
    let mut u = url::Url::parse(base).ok()?;
    if layout.files.len() == 1 && !u.path().ends_with('/') {
        return Some(base.to_string());
    }
    {
        let mut segs = u.path_segments_mut().ok()?;
        segs.pop_if_empty();
        for c in f.path.split('/').filter(|c| !c.is_empty()) {
            segs.push(c);
        }
    }
    Some(u.to_string())
}

/// Pieces being filled from the bytes as they arrive; each full one goes to the engine.
struct Assembler<'a> {
    ctx: &'a Arc<Ctx>,
    piece: u32,
    buf: Vec<u8>,
    adds: JoinSet<(u32, Result<PieceVerdict, TorrentError>)>,
}

impl Assembler<'_> {
    fn feed(&mut self, mut data: &[u8]) {
        while !data.is_empty() {
            let size = self.ctx.layout.piece_size(self.piece) as usize;
            if size == 0 {
                return; // past the last piece (can't happen: runs end with the content)
            }
            let n = (size - self.buf.len()).min(data.len());
            self.buf.extend_from_slice(&data[..n]);
            data = &data[n..];
            if self.buf.len() == size {
                let piece = std::mem::take(&mut self.buf);
                let (c, tid, p) = (self.ctx.client.clone(), self.ctx.tid.clone(), self.piece);
                self.adds.spawn(async move { (p, c.add_piece(tid, p, piece).await) });
                self.piece += 1;
                self.buf = Vec::with_capacity(self.ctx.layout.piece_size(self.piece) as usize);
            }
        }
    }
}

/// Fetch consecutive `pieces` from one mirror and hand each to the engine as it fills.
/// Returns the engine's verdicts and, if the fetch stopped early, why.
async fn fetch_run(ctx: &Arc<Ctx>, base: &str, limiters: &[Arc<Limiter>], pieces: &[u32]) -> (Vec<(u32, PieceVerdict)>, Option<FetchError>) {
    let l = &ctx.layout;
    let first = pieces[0];
    let start = u64::from(first) * l.piece_length;
    let end = (u64::from(first + pieces.len() as u32) * l.piece_length).min(l.total_size);
    let mut asm = Assembler { ctx, piece: first, buf: Vec::with_capacity(l.piece_size(first) as usize), adds: JoinSet::new() };
    let mut error = None;
    for f in &l.files {
        let (a, b) = (start.max(f.offset), end.min(f.offset + f.size));
        if a >= b {
            continue;
        }
        if f.pad {
            asm.feed(&vec![0u8; (b - a) as usize]);
            continue;
        }
        if let Err(e) = fetch_range(ctx, base, f, a - f.offset, b - f.offset, limiters, &mut asm).await {
            error = Some(e);
            break;
        }
    }
    let mut verdicts = Vec::new();
    while let Some(r) = asm.adds.join_next().await {
        match r {
            Ok((p, Ok(v))) => verdicts.push((p, v)),
            Ok((_, Err(TorrentError::Gone(_)))) => error = Some(FetchError::Gone),
            Ok((_, Err(e))) if e.code() == Some(sdm_torrent::ErrorCode::Unavailable) => error = Some(FetchError::Checking),
            Ok((p, Err(e))) => tracing::debug!(piece = p, error = %e, "piece not added"),
            Err(_) => {}
        }
    }
    (verdicts, error)
}

/// Bytes `[from, to)` of file `f` from the mirror, fed to `asm`.
async fn fetch_range(ctx: &Arc<Ctx>, base: &str, f: &PieceFile, from: u64, to: u64, limiters: &[Arc<Limiter>], asm: &mut Assembler<'_>) -> Result<(), FetchError> {
    let url = file_url(base, &ctx.layout, f).ok_or_else(|| FetchError::Net("bad mirror link".into()))?;
    let profile = ctx.m.profile_for(&url);
    // The same per-server limit as SDM's other downloads from that server.
    let _permit = match ctx.m.host_permits(&url, ctx.per_server, profile.as_ref()) {
        Some(s) => Some(s.acquire_owned().await.map_err(|_| FetchError::Net("closed".into()))?),
        None => None,
    };
    let client = ctx.m.client_for_url(&url);
    let whole = from == 0 && to == f.size;
    let req = client.get(&url).header(reqwest::header::RANGE, format!("bytes={from}-{}", to - 1));
    let mut resp = tokio::time::timeout(READ_TIMEOUT, req.send())
        .await
        .map_err(|_| FetchError::Net("timed out".into()))?
        .map_err(|e| FetchError::Net(e.to_string()))?;
    match resp.status().as_u16() {
        206 => {
            let ok = resp
                .headers()
                .get(reqwest::header::CONTENT_RANGE)
                .and_then(|v| v.to_str().ok())
                .and_then(|v| v.strip_prefix("bytes "))
                .and_then(|v| v.split(['-', '/']).next())
                .and_then(|s| s.trim().parse::<u64>().ok())
                == Some(from);
            if !ok {
                return Err(FetchError::Net("the mirror sent another part of the file".into()));
            }
        }
        200 if whole && resp.content_length().is_none_or(|n| n == f.size) => {}
        200 => return Err(FetchError::NoRanges),
        s => return Err(FetchError::Http(s)),
    }
    let mut left = to - from;
    while left > 0 {
        let chunk = match tokio::time::timeout(READ_TIMEOUT, resp.chunk()).await {
            Err(_) => return Err(FetchError::Net("timed out".into())),
            Ok(Err(e)) => return Err(FetchError::Net(e.to_string())),
            Ok(Ok(None)) => return Err(FetchError::Net("the mirror closed the connection early".into())),
            Ok(Ok(Some(c))) => c,
        };
        let n = (chunk.len() as u64).min(left) as usize;
        for l in limiters {
            l.acquire(n).await;
        }
        ctx.stats.bytes.fetch_add(n as u64, Ordering::Relaxed);
        asm.feed(&chunk[..n]);
        left -= n as u64;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn layout(files: &[(&str, u64, bool)]) -> PieceLayout {
        let mut off = 0;
        let files = files
            .iter()
            .map(|&(p, size, pad)| {
                let f = PieceFile { path: p.into(), offset: off, size, pad };
                off += size;
                f
            })
            .collect();
        PieceLayout { piece_length: 16384, num_pieces: off.div_ceil(16384) as u32, total_size: off, name: "x".into(), files, web_seeds: vec![] }
    }

    #[test]
    fn mirror_links_follow_bep19() {
        let single = layout(&[("movie.mkv", 100, false)]);
        let f = &single.files[0];
        assert_eq!(file_url("http://m/files/movie.mkv?sig=a%2Bb", &single, f).unwrap(), "http://m/files/movie.mkv?sig=a%2Bb", "the link is the file");
        assert_eq!(file_url("http://m/files/", &single, f).unwrap(), "http://m/files/movie.mkv");
        assert_eq!(file_url("http://m/files/?t=1", &single, f).unwrap(), "http://m/files/movie.mkv?t=1");

        let multi = layout(&[("Pack/a b.txt", 10, false), (".pad/16374", 16374, true), ("Pack/sub/c#1.bin", 5, false)]);
        let c = &multi.files[2];
        assert_eq!(file_url("https://m/dl/", &multi, c).unwrap(), "https://m/dl/Pack/sub/c%231.bin");
        assert_eq!(file_url("https://m/dl", &multi, c).unwrap(), "https://m/dl/Pack/sub/c%231.bin", "a folder even without the slash");
        assert_eq!(file_url("https://m/dl/?token=x&e=9", &multi, &multi.files[0]).unwrap(), "https://m/dl/Pack/a%20b.txt?token=x&e=9");
    }

    #[test]
    fn piece_sizes() {
        let l = layout(&[("a", 40000, false)]);
        assert_eq!((l.num_pieces, l.piece_size(0), l.piece_size(2), l.piece_size(3)), (3, 16384, 40000 - 32768, 0));
    }

    #[tokio::test]
    async fn local_links_with_a_query_are_refused() {
        let u = |s: &str| url::Url::parse(s).unwrap();
        assert!(local_with_query(&u("http://192.168.1.1/reboot?now=1")).await);
        assert!(local_with_query(&u("http://127.0.0.1:8080/f?x")).await);
        assert!(!local_with_query(&u("http://192.168.1.1/file.iso")).await, "no query: allowed, as in libtorrent");
        assert!(!local_with_query(&u("http://93.184.216.34/file.iso?sig=1")).await);
    }
}
