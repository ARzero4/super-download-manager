//! `sdm` — the resident Super Download Manager service.
//!
//! Owns the download engine and catalog, serves JSON-RPC on the per-user pipe, runs the
//! tray icon, scans + marks finished files, raises notifications and prevents sleep while
//! downloading. The UI (`sdm-ui`) is a separate on-demand client.
//!
//! Usage: `sdm [--headless] [--show]`
//!
//! Windows also starts it with a link to open (`magnet:?…`, a `.torrent` file) or a
//! notification button's `sdm-toast:<token>` (see `toast.rs`); a running service gets
//! those over the pipe.
//!
//! Installed copies are also started by the installer with `--veloapp-*` hook arguments
//! (see `install.rs`).

#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

#[cfg(windows)]
use sdm_service::{install, tray};
use sdm_service::{rpc, toast, update, web};

use rpc::Service;
use sdm_core::manager::parse_hhmm;
use sdm_core::{Manager, Store};
use sdm_ipc::{Client, Listener};
use sdm_proto::{Event, Status};
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

/// Links SDM was asked to open (`sdm.exe magnet:?...`, `sdm.exe C:\x.torrent`,
/// `sdm.exe --add <url>`), as add requests.
fn requests_from_args(args: &[String]) -> Vec<sdm_proto::AddRequest> {
    args.iter()
        .filter(|a| !a.starts_with("--"))
        .filter_map(|a| {
            let a = a.trim().trim_matches('"');
            let lower = a.to_ascii_lowercase();
            let url = if lower.starts_with("magnet:?") || sdm_proto::is_download_url(a) {
                a.to_string()
            } else if lower.ends_with(".torrent") && Path::new(a).is_file() {
                url_from_path(Path::new(a))?
            } else {
                return None;
            };
            Some(sdm_proto::AddRequest { url, start: true, source: Some("shell".into()), ..Default::default() })
        })
        .collect()
}

/// A local file as a `file:///` link.
fn url_from_path(p: &Path) -> Option<String> {
    let abs = std::fs::canonicalize(p).ok()?;
    // canonicalize gives a verbatim path (\\?\C:\...); file: links want C:/...
    let s = abs.to_string_lossy().trim_start_matches(r"\\?\").replace('\\', "/");
    let enc: Vec<String> = s.split('/').map(|seg| seg.replace('%', "%25").replace(' ', "%20").replace('#', "%23")).collect();
    Some(format!("file:///{}", enc.join("/")))
}

fn init_logging(headless: bool) {
    use tracing_subscriber::EnvFilter;
    let filter = EnvFilter::try_from_env("SDM_LOG").unwrap_or_else(|_| EnvFilter::new("info"));
    let dir = sdm_platform::data_dir().join("logs");
    let _ = std::fs::create_dir_all(&dir);
    if headless {
        tracing_subscriber::fmt().with_env_filter(filter).with_writer(std::io::stderr).init();
    } else if let Ok(f) = {
        rotate_logs(&dir);
        std::fs::File::create(dir.join("sdm.log"))
    } {
        tracing_subscriber::fmt()
            .with_env_filter(filter)
            .with_ansi(false)
            .with_writer(std::sync::Mutex::new(f))
            .init();
    }
}

/// Keep the last five logs: sdm.log -> sdm.1.log -> … -> sdm.4.log.
fn rotate_logs(dir: &Path) {
    for i in (1..4).rev() {
        let _ = std::fs::rename(dir.join(format!("sdm.{i}.log")), dir.join(format!("sdm.{}.log", i + 1)));
    }
    let _ = std::fs::rename(dir.join("sdm.log"), dir.join("sdm.1.log"));
}

fn main() {
    // Installer hooks run (and exit) before anything else touches the log or the catalog.
    #[cfg(windows)]
    install::handle_hooks();
    let args: Vec<String> = std::env::args().skip(1).collect();
    let headless = args.iter().any(|a| a == "--headless");
    // A notification button clicked while no SDM was running: its token is gone, so just
    // open the window.
    let show = args.iter().any(|a| a == "--show" || toast::is_toast_uri(a));
    #[cfg(windows)]
    if headless {
        // Release builds use the GUI subsystem; reattach to the launching console.
        unsafe {
            windows_sys::Win32::System::Console::AttachConsole(windows_sys::Win32::System::Console::ATTACH_PARENT_PROCESS);
        }
    }
    // Release builds abort on panic; make sure the reason lands in the log first.
    std::panic::set_hook(Box::new(|info| {
        let bt = std::backtrace::Backtrace::force_capture();
        tracing::error!(%info, backtrace = %bt, "service panicked");
        let _ = std::fs::write(sdm_platform::data_dir().join("logs").join("crash.txt"), format!("{info}
{bt}"));
    }));

    let workers = std::thread::available_parallelism().map(|n| n.get().min(4)).unwrap_or(2);
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(workers)
        .thread_name("sdm-rt")
        .enable_all()
        .build()
        .expect("tokio runtime");

    // Single instance: whoever owns the pipe is the service.
    let listener = match rt.block_on(async { Listener::bind(&sdm_proto::pipe_name()) }) {
        Ok(l) => {
            // Only the service rotates and writes the log: a second `sdm` that just hands
            // a link to the running one used to push the live log down to sdm.1.log.
            init_logging(headless);
            l
        }
        Err(_) => {
            rt.block_on(async {
                if let Ok(c) = Client::connect().await {
                    // A notification button: the running service knows what it does.
                    if let Some(uri) = args.iter().find(|a| toast::is_toast_uri(a)) {
                        let _ = c.call::<serde_json::Value>("toast.activate", serde_json::json!({ "uri": uri })).await;
                        return;
                    }
                    // Links opened with SDM (a magnet link, a .torrent file) go to the running one.
                    for r in requests_from_args(&args) {
                        let _ = c.call::<serde_json::Value>("add", serde_json::to_value(r).unwrap_or_default()).await;
                    }
                    let _ = c.call::<serde_json::Value>("show_window", serde_json::Value::Null).await;
                }
            });
            return;
        }
    };

    // The only instance: install an update downloaded earlier (restarts SDM if it does).
    update::apply_pending(&args);

    sdm_platform::init_app_identity();
    // Notification buttons start this exe with `sdm-toast:…`.
    if let Ok(exe) = std::env::current_exe()
        && let Err(e) = sdm_platform::shell::register_toast_handler(&exe)
    {
        tracing::warn!(error = %e, "notification buttons not registered");
    }
    let db = sdm_platform::data_dir().join("sdm.db");
    let manager = match Store::open(&db).map_err(|e| e.to_string()).and_then(|s| Manager::new(s).map_err(|e| e.to_string())) {
        Ok(m) => m,
        Err(e) => {
            tracing::error!(error = %e, db = %db.display(), "cannot open catalog");
            eprintln!("cannot open catalog {}: {e}", db.display());
            std::process::exit(1);
        }
    };
    let (quit_tx, mut quit_rx) = tokio::sync::mpsc::unbounded_channel();
    let service = Arc::new(Service::new(manager.clone(), quit_tx));
    service.headless.store(headless, std::sync::atomic::Ordering::Relaxed);

    rt.block_on(async {
        manager.set_adapter_probe(sdm_platform::adapter_addrs);
        manager.set_cost_probe(sdm_platform::netcost::connection_cost);
        manager.set_url_opener(sdm_platform::open_url);
        if let Some(dir) = std::env::current_exe().ok().and_then(|e| e.parent().map(Path::to_path_buf)) {
            manager.set_torrent_sidecar(dir.join("sdm-torrent.exe"), sdm_platform::data_dir().join("torrents"));
        }
        manager.set_proxy_resolver(sdm_platform::proxy::resolve);
        manager.set_login_store(sdm_core::manager::LoginStore {
            load: sdm_platform::creds::load,
            save: sdm_platform::creds::save,
            delete: sdm_platform::creds::delete,
        });
        // Taken before anything can finish, so post-processing sees every finished download.
        let finished = manager.take_finished_receiver();
        manager.start();
        for r in requests_from_args(&args) {
            if let Err(e) = manager.add(r) {
                tracing::warn!(error = %e, "link from the command line not added");
            }
        }
        tokio::spawn(sdm_ipc::serve(listener, service.clone()));
        tokio::spawn(post_processing(service.clone(), finished));
        tokio::spawn(keep_awake(manager.clone()));
        tokio::spawn(confirmations(service.clone()));
        tokio::spawn(scheduler(manager.clone()));
        tokio::spawn(finish_action(manager.clone()));
        tokio::spawn(update::background(manager.clone()));
        tokio::spawn(web::run(service.clone()));
        rpc::apply_autostart(manager.settings().start_with_windows);
    });
    tracing::info!(db = %db.display(), pipe = %sdm_proto::pipe_name(), "service started");

    if headless {
        rt.block_on(async {
            tokio::select! {
                _ = tokio::signal::ctrl_c() => {}
                _ = quit_rx.recv() => {}
            }
        });
    } else {
        if show {
            service.show_ui();
        }
        #[cfg(windows)]
        tray::run(&rt, service.clone(), quit_rx);
        #[cfg(not(windows))]
        rt.block_on(async {
            tokio::select! {
                _ = tokio::signal::ctrl_c() => {}
                _ = quit_rx.recv() => {}
            }
        });
    }

    tracing::info!("shutting down");
    rt.block_on(manager.shutdown());
}

/// Security scan + Mark-of-the-Web and notifications for finished downloads.
async fn post_processing(service: Arc<Service>, mut finished: tokio::sync::mpsc::UnboundedReceiver<sdm_proto::DownloadInfo>) {
    let m = service.manager.clone();
    let mut ev = m.subscribe();
    // Post-download actions (extract, move, run, webhook…) run in order on one worker.
    let actions = sdm_core::postproc::spawn_worker(
        m.clone(),
        sdm_core::postproc::Env {
            client: m.http_client(),
            open: sdm_platform::open_path,
            free_space: sdm_platform::free_space,
        },
    );
    // Downloads already reported as paused for lack of disk space (until resumed).
    let mut no_space = std::collections::HashSet::new();
    loop {
        tokio::select! {
            // Every finished download comes here exactly once, however far behind this
            // loop is (the event broadcast below may drop events when it falls behind).
            d = finished.recv() => {
                let Some(d) = d else { return };
                // The scan can take a while; one slow file mustn't hold up the ones behind it.
                tokio::spawn(finish_one(service.clone(), actions.clone(), d));
            }
            e = ev.recv() => match e {
                Ok(Event::Updated { downloads }) => {
                    for d in downloads {
                        let full = d.status == Status::Paused && d.error.as_deref().is_some_and(|e| e.contains("disk space"));
                        if !full {
                            no_space.remove(&d.id);
                        } else if no_space.insert(d.id) {
                            let name = d.display_name();
                            let why = d.error.clone().unwrap_or_default();
                            sdm_platform::notify("Download paused", &format!("{name}: {why}. Free up space, then resume."), None);
                        }
                    }
                }
                Ok(Event::Activity { id: 0, message, error }) => {
                    // Service-wide notices, e.g. the kill switch.
                    sdm_platform::notify(if error { "Downloads stopped" } else { "Downloads continue" }, &message, None);
                }
                Ok(Event::Activity { message, error, .. }) => {
                    // Failures always; a finished extraction too, since it can take a while.
                    if error {
                        sdm_platform::notify("After-download action failed", &message, None);
                    } else if message.starts_with("Extracted") && m.settings().notify_on_complete {
                        sdm_platform::notify("Extracted", &message, None);
                    }
                }
                Ok(_) => {}
                // Only notices were missed: finished downloads have their own channel.
                Err(tokio::sync::broadcast::error::RecvError::Lagged(n)) => {
                    tracing::debug!(missed = n, "post-processing missed some notices");
                }
                Err(tokio::sync::broadcast::error::RecvError::Closed) => return,
            }
        }
    }
}

/// What happens when one download finished: sound, security scan + Mark-of-the-Web, then
/// the after-download actions and a notification (or a "failed" notification).
async fn finish_one(service: Arc<Service>, actions: tokio::sync::mpsc::UnboundedSender<sdm_proto::DownloadInfo>, d: sdm_proto::DownloadInfo) {
    let m = &service.manager;
    let notify = m.settings().notify_on_complete;
    if m.settings().play_sounds {
        sdm_platform::play_sound(d.status == Status::Completed);
    }
    let name = d.display_name();
    if d.status == Status::Completed {
        let Some(path) = d.file_path.clone() else { return };
        let url = d.url.clone();
        let scan = tokio::task::spawn_blocking(move || sdm_platform::scan_and_mark(Path::new(&path), &url, None))
            .await
            .unwrap_or(sdm_platform::ScanResult::Unsupported);
        match scan {
            sdm_platform::ScanResult::Blocked(why) => {
                tracing::warn!(id = d.id, %why, "download blocked by security scan");
                m.mark_failed(d.id, format!("Blocked by security scan: {why}"));
                sdm_platform::notify("Download blocked", &format!("{name} was blocked: {why}"), None);
            }
            _ => {
                if notify {
                    notify_complete(&service, &d, &name);
                }
                let _ = actions.send(d.clone());
            }
        }
    } else if notify {
        let why = d.error.clone().unwrap_or_default();
        let t = &service.toasts;
        let (retry, show) = (t.uri(toast::ToastAction::Retry(d.id)), t.uri(toast::ToastAction::Show));
        let buttons = [sdm_platform::ToastButton { label: "Retry", uri: &retry }];
        sdm_platform::notify_with("Download failed", &format!("{name}: {why}"), Some(&show), &buttons);
    }
}

/// "Download complete" with Open and Show in folder; a click on the text shows the file in
/// its folder, as it always did.
fn notify_complete(service: &Service, d: &sdm_proto::DownloadInfo, name: &str) {
    use toast::ToastAction::{Open, Reveal};
    let (open, reveal) = (service.toasts.uri(Open(d.id)), service.toasts.uri(Reveal(d.id)));
    let buttons = [sdm_platform::ToastButton { label: "Open", uri: &open }, sdm_platform::ToastButton { label: "Show in folder", uri: &reveal }];
    sdm_platform::notify_with("Download complete", name, Some(&reveal), &buttons);
}

/// Captured downloads that need the download-info dialog: show the UI and probe the
/// link so the dialog can display the real name and size.
async fn confirmations(service: Arc<Service>) {
    let m = service.manager.clone();
    let mut ev = m.subscribe();
    loop {
        let d = match ev.recv().await {
            Ok(Event::Confirm { download }) => download,
            Ok(_) => continue,
            Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
            Err(_) => return,
        };
        service.show_ui();
        if d.kind != "http" {
            continue;
        }
        let m = m.clone();
        tokio::spawn(async move {
            match m.probe_download(d.id).await {
                Ok(Some(p)) => m.set_probe(d.id, &p),
                Ok(None) => {}
                Err(e) => tracing::debug!(id = d.id, error = %e, "probe failed"),
            }
        });
    }
}

/// Start/stop all downloads at configured local times.
async fn scheduler(m: Arc<Manager>) {
    use chrono::{Datelike, Local, Timelike};
    let mut fired: Option<(chrono::NaiveDate, &'static str)> = None;
    let mut fired_stop: Option<chrono::NaiveDate> = None;
    loop {
        tokio::time::sleep(Duration::from_secs(15)).await;
        let s = m.settings();
        if !s.schedule_enabled {
            continue;
        }
        let now = Local::now();
        let today = now.date_naive();
        if s.schedule_days & (1 << now.weekday().num_days_from_monday()) == 0 {
            continue;
        }
        let hm = (now.hour(), now.minute());
        if parse_hhmm(&s.schedule_start) == Some(hm) && fired != Some((today, "start")) {
            fired = Some((today, "start"));
            tracing::info!("scheduler: starting downloads");
            m.resume_all();
        }
        if parse_hhmm(&s.schedule_stop) == Some(hm) && fired_stop != Some(today) {
            fired_stop = Some(today);
            tracing::info!("scheduler: pausing downloads");
            m.pause_all();
        }
    }
}

/// Sleep / hibernate / shut down once everything has finished (one-shot setting).
async fn finish_action(m: Arc<Manager>) {
    let mut was_busy = false;
    loop {
        tokio::time::sleep(Duration::from_secs(5)).await;
        let busy = m.list().iter().any(|d| d.status.is_active());
        let action = m.settings().finish_action;
        if was_busy && !busy && action != "none" {
            // Grace period: a new download (or the user changing the setting) cancels it.
            sdm_platform::notify(
                "All downloads finished",
                &format!("The computer will {action} in 60 seconds. Open SDM to cancel."),
                None,
            );
            tokio::time::sleep(Duration::from_secs(60)).await;
            let still_idle = !m.list().iter().any(|d| d.status.is_active());
            let mut s = m.settings();
            if still_idle && s.finish_action == action {
                s.finish_action = "none".into();
                let _ = m.set_settings(s);
                tracing::info!(%action, "performing finish action");
                let _ = sdm_platform::power_action(&action);
            }
        }
        was_busy = busy;
    }
}

async fn keep_awake(m: Arc<Manager>) {
    let k = sdm_platform::KeepAwake::new();
    loop {
        k.set(m.settings().prevent_sleep && m.active_count() > 0);
        tokio::time::sleep(Duration::from_secs(2)).await;
    }
}
