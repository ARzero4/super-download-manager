//! Windows tray icon and message loop (runs on the main thread).

use crate::rpc::Service;
use sdm_proto::live::{ScreenRect, TrayAnchor};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tray_icon::menu::{CheckMenuItem, Menu, MenuEvent, MenuItem, PredefinedMenuItem, Submenu};
use tray_icon::{Icon, MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};
use windows_sys::Win32::UI::WindowsAndMessaging::{DispatchMessageW, GetMessageW, MSG, SetTimer, TranslateMessage};

fn human_speed(bps: f64) -> String {
    if bps >= 1024.0 * 1024.0 {
        format!("{:.1} MB/s", bps / 1024.0 / 1024.0)
    } else {
        format!("{:.0} KB/s", bps / 1024.0)
    }
}

const SPEEDS: [(&str, u64); 6] = [
    ("Unlimited", 0),
    ("512 KB/s", 512 * 1024),
    ("1 MB/s", 1024 * 1024),
    ("2 MB/s", 2 * 1024 * 1024),
    ("5 MB/s", 5 * 1024 * 1024),
    ("10 MB/s", 10 * 1024 * 1024),
];

/// Clipboard monitor: when a copied link looks like a file SDM should download, add it
/// (the download-info dialog asks the user first unless they turned that off).
fn check_clipboard(rt: &tokio::runtime::Runtime, service: &Service, last_seq: &mut u32) {
    use windows_sys::Win32::System::DataExchange::GetClipboardSequenceNumber;
    let seq = unsafe { GetClipboardSequenceNumber() };
    if seq == *last_seq {
        return;
    }
    let first_run = *last_seq == 0;
    *last_seq = seq;
    let s = service.manager.settings();
    if first_run || !s.clipboard_monitor {
        return;
    }
    let Ok(text) = clipboard_win::get_clipboard_string() else { return };
    if text.len() > 64 * 1024 {
        return;
    }
    let known: std::collections::HashSet<String> = service.manager.list().into_iter().map(|d| d.url).collect();
    let mut seen = std::collections::HashSet::new();
    let urls: Vec<String> = text
        .split_whitespace()
        .filter(|t| sdm_proto::is_download_url(t))
        // "Set.part[01:76].rar" stands for 76 links.
        .flat_map(sdm_proto::grab::expand_ranges)
        .filter(|url| {
            // Looks through volume suffixes, so "x.part07.rar", "x.r07" and "x.7z.002" count as archives.
            let ext = sdm_proto::volumes::effective_ext(url);
            (s.capture_extensions.iter().any(|e| e.eq_ignore_ascii_case(&ext)) || ext == "m3u8") && !known.contains(url) && seen.insert(url.clone())
        })
        .take(sdm_core::manager::MAX_LINKS)
        .collect();
    match urls.len() {
        0 => {}
        // One link: the usual capture (with the download-info dialog if that's on).
        1 => {
            let r = sdm_proto::AddRequest { url: urls[0].clone(), start: true, source: Some("clipboard".into()), ..Default::default() };
            if let Err(e) = service.manager.add(r) {
                tracing::debug!(error = %e, "clipboard link rejected");
            }
        }
        // Several: one Link Grabber list to pick from, not one dialog per link.
        _ => {
            let _rt = rt.enter();
            let links = urls.into_iter().map(|url| sdm_proto::grab::GrabLink { url, kind: "link".into(), ..Default::default() }).collect();
            let grab = sdm_proto::grab::Grab { source: "clipboard".into(), links, ..Default::default() };
            match service.manager.open_grab(grab) {
                Ok(_) => service.show_ui(),
                Err(e) => tracing::debug!(error = %e, "clipboard links rejected"),
            }
        }
    }
}

/// Where the icon is, in physical pixels (the flyout sits next to it).
fn anchor_of(t: &tray_icon::TrayIcon) -> Option<TrayAnchor> {
    sdm_platform::screen::physical_coords(|| {
        let r = t.rect()?;
        let icon = ScreenRect { x: r.position.x as i32, y: r.position.y as i32, width: r.size.width, height: r.size.height };
        let work_area = sdm_platform::screen::work_area_at(icon.x + icon.width as i32 / 2, icon.y + icon.height as i32 / 2);
        Some(TrayAnchor { icon, work_area })
    })
}

pub fn run(rt: &tokio::runtime::Runtime, service: Arc<Service>, mut quit_rx: tokio::sync::mpsc::UnboundedReceiver<()>) {
    let open = MenuItem::new("Open Super Download Manager", true, None);
    let pause_all = MenuItem::new("Pause all", true, None);
    let resume_all = MenuItem::new("Resume all", true, None);
    let speed_items: Vec<CheckMenuItem> = SPEEDS.iter().map(|(t, _)| CheckMenuItem::new(*t, true, false, None)).collect();
    let alt_speed = CheckMenuItem::new("Alternative speed", true, false, None);
    let speed_sep = PredefinedMenuItem::separator();
    let mut speed_refs: Vec<&dyn tray_icon::menu::IsMenuItem> = speed_items.iter().map(|i| i as &dyn tray_icon::menu::IsMenuItem).collect();
    speed_refs.extend([&speed_sep as &dyn tray_icon::menu::IsMenuItem, &alt_speed]);
    let speed_menu = Submenu::with_items("Speed limit", true, &speed_refs).expect("submenu");
    let clipboard = CheckMenuItem::new("Monitor clipboard for links", true, false, None);
    let shutdown = CheckMenuItem::new("Shut down when downloads finish", true, false, None);
    let exit = MenuItem::new("Exit", true, None);
    let menu = Menu::new();
    let _ = menu.append_items(&[
        &open,
        &PredefinedMenuItem::separator(),
        &pause_all,
        &resume_all,
        &speed_menu,
        &PredefinedMenuItem::separator(),
        &clipboard,
        &shutdown,
        &PredefinedMenuItem::separator(),
        &exit,
    ]);
    let icon = Icon::from_rgba(sdm_platform::icon::rgba(32), 32, 32).expect("icon");
    let tray = match TrayIconBuilder::new()
        .with_menu(Box::new(menu))
        .with_menu_on_left_click(false)
        .with_tooltip(sdm_platform::APP_NAME)
        .with_icon(icon)
        .build()
    {
        Ok(t) => Some(t),
        Err(e) => {
            tracing::error!(error = %e, "tray icon unavailable; running without it");
            None
        }
    };

    // Wake the loop periodically so we can poll channels and refresh the tooltip.
    unsafe {
        SetTimer(std::ptr::null_mut(), 0, 400, None);
    }
    let mut last_tip = Instant::now() - Duration::from_secs(10);
    let mut clip_seq: u32 = 0;
    let mut msg: MSG = unsafe { std::mem::zeroed() };
    'outer: loop {
        let r = unsafe { GetMessageW(&mut msg, std::ptr::null_mut(), 0, 0) };
        if r == 0 || r == -1 {
            break;
        }
        unsafe {
            TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }

        while let Ok(ev) = MenuEvent::receiver().try_recv() {
            if ev.id == *open.id() {
                service.show_ui();
            } else if ev.id == *pause_all.id() {
                service.manager.pause_all();
            } else if ev.id == *resume_all.id() {
                service.manager.resume_all();
            } else if ev.id == *exit.id() {
                break 'outer;
            } else if ev.id == *clipboard.id() {
                let mut st = service.manager.settings();
                st.clipboard_monitor = !st.clipboard_monitor;
                let _ = service.manager.set_settings(st);
            } else if ev.id == *shutdown.id() {
                let mut st = service.manager.settings();
                st.finish_action = if st.finish_action == "shutdown" { "none".into() } else { "shutdown".into() };
                let _ = service.manager.set_settings(st);
            } else if ev.id == *alt_speed.id() {
                let alt = !service.manager.settings().alt_speed;
                let _ = service.manager.set_speed_limit(sdm_proto::live::SpeedLimitChange { alt: Some(alt), ..Default::default() });
            } else if let Some(i) = speed_items.iter().position(|it| ev.id == *it.id()) {
                let mut st = service.manager.settings();
                st.global_speed_limit = SPEEDS[i].1;
                let _ = service.manager.set_settings(st);
            }
        }
        while let Ok(ev) = TrayIconEvent::receiver().try_recv() {
            match ev {
                // One click: the flyout (a UI without one shows its window, as before).
                TrayIconEvent::Click { button: MouseButton::Left, button_state: MouseButtonState::Up, .. } => {
                    service.set_tray_anchor(tray.as_ref().and_then(anchor_of));
                    service.show_flyout();
                }
                TrayIconEvent::DoubleClick { button: MouseButton::Left, .. } => service.show_ui(),
                _ => {}
            }
        }
        if quit_rx.try_recv().is_ok() {
            break;
        }
        check_clipboard(rt, &service, &mut clip_seq);
        if last_tip.elapsed() >= Duration::from_secs(1) {
            last_tip = Instant::now();
            // Reflect current settings in the check marks.
            let st = service.manager.settings();
            for (i, it) in speed_items.iter().enumerate() {
                it.set_checked(SPEEDS[i].1 == st.global_speed_limit);
            }
            alt_speed.set_checked(st.alt_speed);
            clipboard.set_checked(st.clipboard_monitor);
            // The taskbar can move or change size; keep `tray.rect` current.
            service.set_tray_anchor(tray.as_ref().and_then(anchor_of));
            shutdown.set_checked(st.finish_action == "shutdown");
            if let Some(t) = &tray {
                let active = service.manager.active_count();
                let tip = if active == 0 {
                    format!("{} — idle", sdm_platform::APP_NAME)
                } else {
                    format!(
                        "{} — {} active, {}",
                        sdm_platform::APP_NAME,
                        active,
                        human_speed(service.manager.total_speed())
                    )
                };
                let _ = t.set_tooltip(Some(tip));
            }
        }
    }
    drop(tray);
    let _ = rt;
}
