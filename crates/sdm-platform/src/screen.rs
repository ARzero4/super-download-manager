//! Screen geometry for placing the tray flyout (UI redesign R8). Everything is in physical
//! pixels, as winit (and so the UI) uses them.

use sdm_proto::live::ScreenRect;

/// Run `f` with this thread per-monitor DPI aware, so coordinates the system returns to it
/// (`Shell_NotifyIconGetRect`, monitor work areas) are physical pixels. The service itself
/// is DPI unaware, and would otherwise get them scaled to 96 DPI.
pub fn physical_coords<T>(f: impl FnOnce() -> T) -> T {
    #[cfg(windows)]
    {
        use windows::Win32::UI::HiDpi::{DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetThreadDpiAwarenessContext};
        let prev = unsafe { SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) };
        let out = f();
        if !prev.is_invalid() {
            unsafe { SetThreadDpiAwarenessContext(prev) };
        }
        out
    }
    #[cfg(not(windows))]
    f()
}

/// The work area (screen minus the taskbar) of the monitor nearest to `(x, y)`. Call it
/// inside [`physical_coords`] for physical pixels.
pub fn work_area_at(x: i32, y: i32) -> Option<ScreenRect> {
    #[cfg(windows)]
    {
        use windows::Win32::Foundation::POINT;
        use windows::Win32::Graphics::Gdi::{GetMonitorInfoW, MONITOR_DEFAULTTONEAREST, MONITORINFO, MonitorFromPoint};
        let mut mi = MONITORINFO { cbSize: size_of::<MONITORINFO>() as u32, ..Default::default() };
        let ok = unsafe { GetMonitorInfoW(MonitorFromPoint(POINT { x, y }, MONITOR_DEFAULTTONEAREST), &mut mi) };
        if !ok.as_bool() {
            return None;
        }
        let r = mi.rcWork;
        Some(ScreenRect { x: r.left, y: r.top, width: r.right.saturating_sub(r.left).max(0) as u32, height: r.bottom.saturating_sub(r.top).max(0) as u32 })
    }
    #[cfg(not(windows))]
    {
        let _ = (x, y);
        None
    }
}

/// The scale factor (effective DPI / 96) of the monitor nearest to `(x, y)` in physical
/// pixels: the tray flyout's size on the monitor it opens on, before its window exists.
pub fn scale_at(x: i32, y: i32) -> Option<f32> {
    #[cfg(windows)]
    {
        use windows::Win32::Foundation::POINT;
        use windows::Win32::Graphics::Gdi::{MONITOR_DEFAULTTONEAREST, MonitorFromPoint};
        use windows::Win32::UI::HiDpi::{GetDpiForMonitor, MDT_EFFECTIVE_DPI};
        let (mut dx, mut dy) = (0u32, 0u32);
        unsafe { GetDpiForMonitor(MonitorFromPoint(POINT { x, y }, MONITOR_DEFAULTTONEAREST), MDT_EFFECTIVE_DPI, &mut dx, &mut dy) }.ok()?;
        (dx > 0).then(|| dx as f32 / 96.0)
    }
    #[cfg(not(windows))]
    {
        let _ = (x, y);
        None
    }
}

/// Let the next process that asks bring a window to the front (Windows only lets the
/// process the user last clicked do that). The tray's owner calls it before asking the UI
/// to show its flyout or window.
pub fn allow_foreground() {
    #[cfg(windows)]
    {
        use windows::Win32::UI::WindowsAndMessaging::{ASFW_ANY, AllowSetForegroundWindow};
        // Fails harmlessly when this process may not pass the right on.
        let _ = unsafe { AllowSetForegroundWindow(ASFW_ANY) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scale_of_the_primary_monitor() {
        let s = physical_coords(|| scale_at(0, 0));
        if cfg!(windows) {
            let s = s.expect("a monitor");
            assert!((1.0..=5.0).contains(&s), "{s}");
        } else {
            assert!(s.is_none());
        }
    }

    #[test]
    fn work_area_of_the_primary_monitor() {
        let area = physical_coords(|| work_area_at(0, 0));
        if cfg!(windows) {
            // Test machines (and CI) always have a desktop, if only a virtual one.
            let a = area.expect("a monitor");
            assert!(a.width > 0 && a.height > 0, "{a:?}");
        } else {
            assert!(area.is_none());
        }
    }
}
