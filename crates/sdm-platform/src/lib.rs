//! OS integration for SDM. Windows is first-class; other platforms get safe fallbacks.

pub mod creds;
pub mod fileicon;
pub mod firewall;
pub mod netcost;
pub mod icon;
pub mod proxy;
pub mod screen;
pub mod shell;

pub use fileicon::{FileIcon, file_type_icon};

use std::path::{Path, PathBuf};

pub const APP_NAME: &str = "Super Download Manager";
pub const APP_ID: &str = "SuperDownloadManager";
/// AppUserModelID used for toasts and taskbar grouping.
pub const AUMID: &str = "SuperDownloadManager.SDM";

/// Per-user data directory. Portable mode: if `portable.txt` sits next to the executable,
/// data lives in `<exe dir>/data`.
pub fn data_dir() -> PathBuf {
    if let Ok(exe) = std::env::current_exe()
        && let Some(dir) = exe.parent()
            && dir.join("portable.txt").exists() {
                return dir.join("data");
            }
    let base = std::env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("XDG_DATA_HOME").map(PathBuf::from))
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".local/share")))
        .unwrap_or_else(|| PathBuf::from("."));
    base.join(APP_ID)
}

/// Outcome of handing a finished file to the OS security layer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ScanResult {
    /// Marked with Mark-of-the-Web and passed the registered antivirus (if any).
    Clean,
    /// Blocked by policy or antivirus; the file may have been removed.
    Blocked(String),
    /// Security layer unavailable on this platform.
    Unsupported,
}

#[cfg(windows)]
mod win {
    pub fn adapters() -> Vec<super::Adapter> {
        use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
        use windows::Win32::NetworkManagement::IpHelper::{
            GAA_FLAG_SKIP_ANYCAST, GAA_FLAG_SKIP_DNS_SERVER, GAA_FLAG_SKIP_MULTICAST, GetAdaptersAddresses, IP_ADAPTER_ADDRESSES_LH,
        };
        use windows::Win32::NetworkManagement::Ndis::IfOperStatusUp;
        use windows::Win32::Networking::WinSock::{AF_INET, AF_INET6, AF_UNSPEC, SOCKADDR_IN, SOCKADDR_IN6};
        const ERROR_BUFFER_OVERFLOW: u32 = 111;
        const IF_TYPE_SOFTWARE_LOOPBACK: u32 = 24;
        const IF_TYPE_PPP: u32 = 23;
        const IF_TYPE_TUNNEL: u32 = 131;
        let flags = GAA_FLAG_SKIP_ANYCAST | GAA_FLAG_SKIP_MULTICAST | GAA_FLAG_SKIP_DNS_SERVER;
        let mut size: u32 = 16 * 1024;
        let mut buf: Vec<u64> = Vec::new(); // u64 for alignment
        let mut ok = false;
        for _ in 0..4 {
            buf = vec![0u64; (size as usize).div_ceil(8)];
            let r = unsafe { GetAdaptersAddresses(AF_UNSPEC.0 as u32, flags, None, Some(buf.as_mut_ptr() as *mut IP_ADAPTER_ADDRESSES_LH), &mut size) };
            if r == 0 {
                ok = true;
                break;
            }
            if r != ERROR_BUFFER_OVERFLOW {
                return Vec::new();
            }
        }
        if !ok {
            return Vec::new();
        }
        let mut out = Vec::new();
        let mut p = buf.as_ptr() as *const IP_ADAPTER_ADDRESSES_LH;
        while !p.is_null() {
            let a = unsafe { &*p };
            p = a.Next;
            if a.IfType == IF_TYPE_SOFTWARE_LOOPBACK {
                continue;
            }
            let name = unsafe { a.FriendlyName.to_string() }.unwrap_or_default();
            let description = unsafe { a.Description.to_string() }.unwrap_or_default();
            let mut addrs: Vec<IpAddr> = Vec::new();
            let mut u = a.FirstUnicastAddress;
            while !u.is_null() {
                let ua = unsafe { &*u };
                u = ua.Next;
                let sa = ua.Address.lpSockaddr;
                if sa.is_null() {
                    continue;
                }
                let family = unsafe { (*sa).sa_family };
                if family == AF_INET {
                    let sin = unsafe { &*(sa as *const SOCKADDR_IN) };
                    let b = unsafe { sin.sin_addr.S_un.S_addr }.to_ne_bytes();
                    addrs.push(IpAddr::V4(Ipv4Addr::from(b)));
                } else if family == AF_INET6 {
                    let sin6 = unsafe { &*(sa as *const SOCKADDR_IN6) };
                    let ip = Ipv6Addr::from(unsafe { sin6.sin6_addr.u.Byte });
                    // Link-local addresses can't reach the internet.
                    if (ip.segments()[0] & 0xffc0) != 0xfe80 {
                        addrs.push(IpAddr::V6(ip));
                    }
                }
            }
            if addrs.is_empty() {
                continue;
            }
            addrs.sort_by_key(|a| a.is_ipv6());
            let d = description.to_ascii_lowercase();
            let vpn = matches!(a.IfType, IF_TYPE_PPP | IF_TYPE_TUNNEL)
                || ["vpn", "wireguard", "tap-", "tun", "openvpn", "wintun", "tailscale", "zerotier"].iter().any(|k| d.contains(k) || name.to_ascii_lowercase().contains(k));
            out.push(super::Adapter { name, description, up: a.OperStatus == IfOperStatusUp, addrs, vpn });
        }
        out
    }

    use super::*;
    use windows::Win32::Foundation::RPC_E_CHANGED_MODE;
    use windows::Win32::System::Com::{
        CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED, CoCreateInstance, CoInitializeEx, CoUninitialize,
    };
    use windows::Win32::UI::Shell::{AttachmentServices, IAttachmentExecute};
    use windows::core::{GUID, HSTRING, PCWSTR};

    // Stable client GUID so per-app attachment settings apply to SDM.
    const CLIENT_GUID: GUID = GUID::from_u128(0x5d3c_2b1a_8e4f_4c6d_9a7b_1f2e_3d4c_5b6a);

    /// Apply Mark-of-the-Web and run the registered antivirus, exactly like browsers do.
    /// Blocking. Attachment Services is apartment-threaded, so each call runs on its own
    /// short-lived STA thread (pool threads may already be in the MTA).
    pub fn scan_and_mark(path: &Path, source_url: &str, referrer: Option<&str>) -> ScanResult {
        let path = path.to_path_buf();
        let src = source_url.to_string();
        let referrer = referrer.map(str::to_string);
        std::thread::spawn(move || unsafe {
            let hr = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
            if hr.is_err() && hr != RPC_E_CHANGED_MODE {
                return ScanResult::Blocked(format!("COM init failed: {hr:?}"));
            }
            let r = scan_sta(&path, &src, referrer.as_deref());
            if hr.is_ok() {
                CoUninitialize();
            }
            r
        })
        .join()
        .unwrap_or_else(|_| ScanResult::Blocked("scanner thread panicked".into()))
    }

    fn scan_sta(path: &Path, source_url: &str, referrer: Option<&str>) -> ScanResult {
        unsafe {
            let ae: IAttachmentExecute = match CoCreateInstance(&AttachmentServices, None, CLSCTX_INPROC_SERVER) {
                Ok(a) => a,
                Err(e) => return ScanResult::Blocked(format!("attachment services unavailable: {e}")),
            };
            let p = HSTRING::from(path.as_os_str());
            let src = HSTRING::from(source_url);
            let _ = ae.SetClientGuid(&CLIENT_GUID);
            if let Err(e) = ae.SetLocalPath(PCWSTR(p.as_ptr())) {
                return ScanResult::Blocked(e.to_string());
            }
            let _ = ae.SetSource(PCWSTR(src.as_ptr()));
            if let Some(r) = referrer {
                let r = HSTRING::from(r);
                let _ = ae.SetReferrer(PCWSTR(r.as_ptr()));
            }
            match ae.Save() {
                Ok(()) => ScanResult::Clean,
                Err(e) => ScanResult::Blocked(e.message().to_string()),
            }
        }
    }

    pub fn set_app_id() {
        use windows::Win32::UI::Shell::SetCurrentProcessExplicitAppUserModelID;
        unsafe {
            let _ = SetCurrentProcessExplicitAppUserModelID(&HSTRING::from(AUMID));
        }
    }

    /// Register the AUMID so an unpackaged app can raise toasts.
    pub fn register_app_id(icon: Option<&Path>) {
        use winreg::RegKey;
        use winreg::enums::HKEY_CURRENT_USER;
        let hkcu = RegKey::predef(HKEY_CURRENT_USER);
        if let Ok((k, _)) = hkcu.create_subkey(format!(r"Software\Classes\AppUserModelId\{AUMID}")) {
            let _ = k.set_value("DisplayName", &APP_NAME);
            if let Some(i) = icon {
                let _ = k.set_value("IconUri", &i.to_string_lossy().into_owned());
            }
        }
    }

    /// Show a toast built by [`super::toast_xml`].
    pub fn toast(xml: &str) -> windows::core::Result<()> {
        use windows::Data::Xml::Dom::XmlDocument;
        use windows::UI::Notifications::{ToastNotification, ToastNotificationManager};
        let doc = XmlDocument::new()?;
        doc.LoadXml(&HSTRING::from(xml))?;
        let t = ToastNotification::CreateToastNotification(&doc)?;
        ToastNotificationManager::CreateToastNotifierWithId(&HSTRING::from(AUMID))?.Show(&t)
    }

    pub fn set_keep_awake(on: bool) {
        use windows::Win32::System::Power::{ES_CONTINUOUS, ES_SYSTEM_REQUIRED, SetThreadExecutionState};
        unsafe {
            if on {
                SetThreadExecutionState(ES_CONTINUOUS | ES_SYSTEM_REQUIRED);
            } else {
                SetThreadExecutionState(ES_CONTINUOUS);
            }
        }
    }

    pub fn set_autostart(enabled: bool, command: &str) -> std::io::Result<()> {
        use winreg::RegKey;
        use winreg::enums::{HKEY_CURRENT_USER, KEY_SET_VALUE};
        let run = RegKey::predef(HKEY_CURRENT_USER)
            .open_subkey_with_flags(r"Software\Microsoft\Windows\CurrentVersion\Run", KEY_SET_VALUE)?;
        if enabled { run.set_value(APP_ID, &command) } else { run.delete_value(APP_ID).or(Ok(())) }
    }
}

/// Mark-of-the-Web + antivirus scan for a finished download. Blocking.
pub fn scan_and_mark(path: &Path, source_url: &str, referrer: Option<&str>) -> ScanResult {
    #[cfg(windows)]
    {
        win::scan_and_mark(path, source_url, referrer)
    }
    #[cfg(not(windows))]
    {
        let _ = (path, source_url, referrer);
        ScanResult::Unsupported
    }
}

/// One-time process setup: AppUserModelID registration for toasts and taskbar identity.
pub fn init_app_identity() {
    #[cfg(windows)]
    {
        win::register_app_id(None);
        win::set_app_id();
    }
}

/// Show a desktop notification. `folder`: clicking opens it. Best effort.
pub fn notify(title: &str, body: &str, folder: Option<&Path>) {
    match folder {
        Some(f) => {
            let uri = file_uri(f);
            notify_with(title, body, Some(&uri), &[ToastButton { label: "Open folder", uri: &uri }]);
        }
        None => notify_with(title, body, None, &[]),
    }
}

/// A button on a notification. Clicking it opens `uri` (protocol activation), which works
/// even when no SDM window is open and after SDM restarted.
#[derive(Debug, Clone, Copy)]
pub struct ToastButton<'a> {
    pub label: &'a str,
    pub uri: &'a str,
}

/// Show a desktop notification: clicking its body opens `launch`, each button its own
/// address (Windows shows at most five). Best effort.
pub fn notify_with(title: &str, body: &str, launch: Option<&str>, buttons: &[ToastButton]) {
    let xml = toast_xml(title, body, launch, buttons);
    #[cfg(windows)]
    if let Err(e) = win::toast(&xml) {
        tracing::debug!(error = %e, "toast failed");
    }
    #[cfg(not(windows))]
    let _ = xml;
}

/// The toast's XML (ToastGeneric template, protocol activation).
pub fn toast_xml(title: &str, body: &str, launch: Option<&str>, buttons: &[ToastButton]) -> String {
    let launch = launch.map(|u| format!(r#" activationType="protocol" launch="{}""#, xml_escape(u))).unwrap_or_default();
    let actions: String = buttons
        .iter()
        .take(5)
        .map(|b| format!(r#"<action content="{}" activationType="protocol" arguments="{}"/>"#, xml_escape(b.label), xml_escape(b.uri)))
        .collect();
    let actions = if actions.is_empty() { actions } else { format!("<actions>{actions}</actions>") };
    format!(
        r#"<toast{launch}><visual><binding template="ToastGeneric"><text>{}</text><text>{}</text></binding></visual>{actions}</toast>"#,
        xml_escape(title),
        xml_escape(body)
    )
}

fn xml_escape(s: &str) -> String {
    s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;").replace('\'', "&apos;")
}

/// A local path as a `file:///` address.
fn file_uri(p: &Path) -> String {
    let s = p.to_string_lossy().replace('\\', "/");
    let enc: String = s
        .chars()
        .map(|c| match c {
            ' ' => "%20".to_string(),
            '#' => "%23".to_string(),
            '%' => "%25".to_string(),
            c => c.to_string(),
        })
        .collect();
    format!("file:///{enc}")
}

/// Prevent (or allow) system sleep. Applies to the calling thread, so call it from a
/// long-lived thread (see [`KeepAwake`]).
pub fn set_keep_awake(on: bool) {
    #[cfg(windows)]
    win::set_keep_awake(on);
    #[cfg(not(windows))]
    let _ = on;
}

/// Owns a dedicated thread holding the "system required" execution state.
pub struct KeepAwake {
    tx: std::sync::mpsc::Sender<bool>,
}

impl KeepAwake {
    pub fn new() -> Self {
        let (tx, rx) = std::sync::mpsc::channel::<bool>();
        std::thread::Builder::new()
            .name("sdm-keep-awake".into())
            .spawn(move || {
                let mut cur = false;
                while let Ok(v) = rx.recv() {
                    if v != cur {
                        set_keep_awake(v);
                        cur = v;
                    }
                }
                set_keep_awake(false);
            })
            .expect("spawn keep-awake thread");
        Self { tx }
    }

    pub fn set(&self, on: bool) {
        let _ = self.tx.send(on);
    }
}

impl Default for KeepAwake {
    fn default() -> Self {
        Self::new()
    }
}

fn spawn_detached(cmd: &mut std::process::Command) -> std::io::Result<()> {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    cmd.spawn().map(|_| ())
}

/// Open a file with its default application.
pub fn open_path(path: &Path) -> std::io::Result<()> {
    #[cfg(windows)]
    return spawn_detached(std::process::Command::new("explorer.exe").arg(path));
    #[cfg(target_os = "macos")]
    return spawn_detached(std::process::Command::new("open").arg(path));
    #[cfg(all(unix, not(target_os = "macos")))]
    return spawn_detached(std::process::Command::new("xdg-open").arg(path));
}

/// Open a web link in the default browser. Only http(s) links, so a crafted address
/// can't start a program.
pub fn open_url(url: &str) -> std::io::Result<()> {
    let lower = url.trim_start().to_ascii_lowercase();
    if !(lower.starts_with("http://") || lower.starts_with("https://")) {
        return Err(std::io::Error::new(std::io::ErrorKind::InvalidInput, "only http(s) links can be opened"));
    }
    #[cfg(windows)]
    return spawn_detached(std::process::Command::new("explorer.exe").arg(url));
    #[cfg(target_os = "macos")]
    return spawn_detached(std::process::Command::new("open").arg(url));
    #[cfg(all(unix, not(target_os = "macos")))]
    return spawn_detached(std::process::Command::new("xdg-open").arg(url));
}

/// The program Windows opens files of type `ext` (".mkv") with, if it's a plain
/// executable (not a browser or a Store app, which can't take a web address).
pub fn player_for(ext: &str) -> Option<PathBuf> {
    #[cfg(windows)]
    {
        use windows::Win32::UI::Shell::{ASSOCF_NONE, ASSOCSTR_EXECUTABLE, AssocQueryStringW};
        use windows::core::{HSTRING, PWSTR, w};
        let ext = HSTRING::from(if ext.starts_with('.') { ext.to_string() } else { format!(".{ext}") });
        let mut buf = vec![0u16; 1024];
        let mut len = buf.len() as u32;
        // SAFETY: `buf` holds `len` UTF-16 units; the call writes at most that many.
        let r = unsafe { AssocQueryStringW(ASSOCF_NONE, ASSOCSTR_EXECUTABLE, &ext, w!("open"), Some(PWSTR(buf.as_mut_ptr())), &mut len) };
        if r.is_err() {
            return None;
        }
        let path = PathBuf::from(String::from_utf16_lossy(&buf[..len.saturating_sub(1) as usize]));
        let exe = path.file_name()?.to_string_lossy().to_ascii_lowercase();
        let browser = ["msedge.exe", "chrome.exe", "firefox.exe", "brave.exe", "opera.exe", "vivaldi.exe", "iexplore.exe"];
        (path.is_file() && exe.ends_with(".exe") && !browser.contains(&exe.as_str()) && exe != "applicationframehost.exe").then_some(path)
    }
    #[cfg(not(windows))]
    {
        let _ = ext;
        None
    }
}

/// Open a web address in the default player for `ext` if it takes addresses, else in
/// the browser.
pub fn open_in_player(ext: &str, url: &str) -> std::io::Result<()> {
    if let Some(player) = player_for(ext) {
        return spawn_detached(std::process::Command::new(player).arg(url));
    }
    open_url(url)
}

/// Play the Windows sound for a finished (`ok`) or failed download.
pub fn play_sound(ok: bool) {
    #[cfg(windows)]
    {
        use windows::Win32::System::Diagnostics::Debug::MessageBeep;
        use windows::Win32::UI::WindowsAndMessaging::{MB_ICONHAND, MB_OK};
        // SAFETY: plain call; plays asynchronously.
        let _ = unsafe { MessageBeep(if ok { MB_OK } else { MB_ICONHAND }) };
    }
    #[cfg(not(windows))]
    let _ = ok;
}

/// Show a file selected in the file manager (or open its folder).
pub fn reveal_path(path: &Path) -> std::io::Result<()> {
    #[cfg(windows)]
    {
        if path.exists() {
            use std::os::windows::process::CommandExt;
            let mut c = std::process::Command::new("explorer.exe");
            // explorer needs the comma syntax verbatim, so build the raw command line.
            c.raw_arg(format!("/select,\"{}\"", path.display()));
            return spawn_detached(&mut c);
        }
        let dir = path.parent().unwrap_or(path);
        spawn_detached(std::process::Command::new("explorer.exe").arg(dir))
    }
    #[cfg(target_os = "macos")]
    return spawn_detached(std::process::Command::new("open").arg("-R").arg(path));
    #[cfg(all(unix, not(target_os = "macos")))]
    return spawn_detached(std::process::Command::new("xdg-open").arg(path.parent().unwrap_or(path)));
}

/// Sleep, hibernate or shut down the computer ("shutdown" gives Windows' own 60 s warning
/// so the user can still abort with `shutdown /a`).
pub fn power_action(kind: &str) -> std::io::Result<()> {
    #[cfg(windows)]
    {
        let mut c = std::process::Command::new("shutdown.exe");
        match kind {
            "shutdown" => c.args(["/s", "/t", "60", "/c", "Super Download Manager finished all downloads."]),
            // /h hibernates.
            "hibernate" => c.arg("/h"),
            // Sleep: SetSuspendState(FALSE, …) directly. Through rundll32 the arguments
            // arrive garbled and Windows may hibernate instead.
            "sleep" => return suspend(),
            _ => return Ok(()),
        };
        spawn_detached(&mut c)
    }
    #[cfg(not(windows))]
    {
        let _ = kind;
        Ok(())
    }
}

/// Put the computer to sleep (not hibernate). Returns at once; the call that suspends
/// runs on its own thread (it only returns after wake-up).
#[cfg(windows)]
fn suspend() -> std::io::Result<()> {
    use windows::Win32::Foundation::{CloseHandle, HANDLE, LUID};
    use windows::Win32::Security::{
        AdjustTokenPrivileges, LUID_AND_ATTRIBUTES, LookupPrivilegeValueW, SE_PRIVILEGE_ENABLED, SE_SHUTDOWN_NAME,
        TOKEN_ADJUST_PRIVILEGES, TOKEN_PRIVILEGES, TOKEN_QUERY,
    };
    use windows::Win32::System::Power::SetSuspendState;
    use windows::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};
    // SetSuspendState needs the shutdown privilege enabled (users hold it, disabled).
    // SAFETY: plain Win32 calls on our own process token, closed afterwards.
    unsafe {
        let mut token = HANDLE::default();
        if OpenProcessToken(GetCurrentProcess(), TOKEN_ADJUST_PRIVILEGES | TOKEN_QUERY, &mut token).is_ok() {
            let mut luid = LUID::default();
            if LookupPrivilegeValueW(windows::core::PCWSTR::null(), SE_SHUTDOWN_NAME, &mut luid).is_ok() {
                let tp = TOKEN_PRIVILEGES { PrivilegeCount: 1, Privileges: [LUID_AND_ATTRIBUTES { Luid: luid, Attributes: SE_PRIVILEGE_ENABLED }] };
                let _ = AdjustTokenPrivileges(token, false, Some(&tp), 0, None, None);
            }
            let _ = CloseHandle(token);
        }
    }
    std::thread::Builder::new().name("sdm-sleep".into()).spawn(|| {
        // SAFETY: plain call. FALSE, FALSE, FALSE: sleep, not forced, wake events allowed.
        if !unsafe { SetSuspendState(false, false, false) } {
            tracing::warn!(error = %std::io::Error::last_os_error(), "could not put the computer to sleep");
        }
    })?;
    Ok(())
}

/// Whether Windows apps are set to the dark theme.
pub fn system_prefers_dark() -> bool {
    #[cfg(windows)]
    {
        use winreg::RegKey;
        use winreg::enums::HKEY_CURRENT_USER;
        RegKey::predef(HKEY_CURRENT_USER)
            .open_subkey(r"Software\Microsoft\Windows\CurrentVersion\Themes\Personalize")
            .and_then(|k| k.get_value::<u32, _>("AppsUseLightTheme"))
            .map(|v| v == 0)
            .unwrap_or(true)
    }
    #[cfg(not(windows))]
    true
}

/// The Windows accent palette as `(light2, dark1)` RGB — the shades WinUI uses
/// for accent elements in dark and light mode. `None` when unavailable.
pub fn accent_palette() -> Option<([u8; 3], [u8; 3])> {
    #[cfg(windows)]
    {
        use winreg::RegKey;
        use winreg::enums::HKEY_CURRENT_USER;
        let key = RegKey::predef(HKEY_CURRENT_USER).open_subkey(r"Software\Microsoft\Windows\CurrentVersion\Explorer\Accent").ok()?;
        let raw = key.get_raw_value("AccentPalette").ok()?;
        let b = raw.bytes;
        if b.len() < 32 {
            return None;
        }
        // Eight RGBA entries: Light3, Light2, Light1, Accent, Dark1, Dark2, Dark3, (unused).
        Some(([b[4], b[5], b[6]], [b[16], b[17], b[18]]))
    }
    #[cfg(not(windows))]
    None
}

/// Free bytes available to the user on the volume holding `path`.
pub fn free_space(path: &std::path::Path) -> Option<u64> {
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        use windows::Win32::Storage::FileSystem::GetDiskFreeSpaceExW;
        use windows::core::PCWSTR;
        // Walk up to an existing ancestor (the folder may not exist yet).
        let mut p = path;
        while !p.exists() {
            p = p.parent()?;
        }
        let wide: Vec<u16> = p.as_os_str().encode_wide().chain(Some(0)).collect();
        let mut free = 0u64;
        // SAFETY: `wide` is NUL-terminated and outlives the call; out pointer is valid.
        unsafe { GetDiskFreeSpaceExW(PCWSTR(wide.as_ptr()), Some(&mut free), None, None) }.ok()?;
        Some(free)
    }
    #[cfg(not(windows))]
    {
        let _ = path;
        None
    }
}

/// Start with the user session (HKCU Run key on Windows).
/// A network adapter (for "send downloads only through this adapter").
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Adapter {
    /// The name shown in Windows' network settings, e.g. "Wi-Fi" or "ProtonVPN".
    pub name: String,
    pub description: String,
    pub up: bool,
    /// IPv4 addresses first.
    pub addrs: Vec<std::net::IpAddr>,
    /// Looks like a VPN / tunnel (for sorting the list; not a guarantee).
    pub vpn: bool,
}

/// Network adapters with at least one address (loopback excluded).
pub fn adapters() -> Vec<Adapter> {
    #[cfg(windows)]
    {
        win::adapters()
    }
    #[cfg(not(windows))]
    {
        Vec::new()
    }
}

/// Addresses of the adapter called `name` while it is up; None when it's down or gone.
pub fn adapter_addrs(name: &str) -> Option<Vec<std::net::IpAddr>> {
    adapters().into_iter().find(|a| a.name.eq_ignore_ascii_case(name) && a.up).map(|a| a.addrs).filter(|a| !a.is_empty())
}

/// Internet Download Manager's download list: for each numbered key under
/// `HKCU\Software\DownloadManager`, its string values as (name, data). Read-only.
/// None when IDM's key doesn't exist.
pub fn idm_entries() -> Option<Vec<Vec<(String, String)>>> {
    #[cfg(windows)]
    {
        use winreg::RegKey;
        use winreg::enums::{HKEY_CURRENT_USER, KEY_READ, REG_EXPAND_SZ, REG_SZ};
        let root = RegKey::predef(HKEY_CURRENT_USER).open_subkey_with_flags(r"Software\DownloadManager", KEY_READ).ok()?;
        let mut names: Vec<(u64, String)> = root
            .enum_keys()
            .filter_map(Result::ok)
            .filter_map(|k| k.parse::<u64>().ok().map(|n| (n, k)))
            .collect();
        names.sort();
        let mut out = Vec::new();
        for (_, name) in names {
            let Ok(key) = root.open_subkey_with_flags(&name, KEY_READ) else { continue };
            let values: Vec<(String, String)> = key
                .enum_values()
                .filter_map(Result::ok)
                .filter(|(_, v)| matches!(v.vtype, REG_SZ | REG_EXPAND_SZ))
                .map(|(n, v)| (n, v.to_string().trim_end_matches('\0').to_string()))
                .collect();
            out.push(values);
        }
        Some(out)
    }
    #[cfg(not(windows))]
    {
        None
    }
}

pub fn set_autostart(enabled: bool, command: &str) -> std::io::Result<()> {
    #[cfg(windows)]
    return win::set_autostart(enabled, command);
    #[cfg(not(windows))]
    {
        let _ = (enabled, command);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[cfg(windows)]
    fn mark_of_the_web_is_applied() {
        let dir = std::env::temp_dir().join(format!("sdm-motw-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let f = dir.join("sample.txt");
        std::fs::write(&f, b"hello").unwrap();
        let r = scan_and_mark(&f, "https://example.com/sample.txt", Some("https://example.com/"));
        assert_eq!(r, ScanResult::Clean);
        // The Zone.Identifier alternate data stream should now exist.
        let ads = format!("{}:Zone.Identifier", f.display());
        let zone = std::fs::read_to_string(&ads).expect("Zone.Identifier stream");
        assert!(zone.contains("ZoneId=3"), "{zone}");
        assert!(zone.contains("example.com"), "{zone}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn data_dir_is_named() {
        assert!(data_dir().ends_with(APP_ID) || data_dir().ends_with("data"));
    }

    #[test]
    fn toast_xml_has_escaped_buttons() {
        let b = [ToastButton { label: "Open", uri: "sdm-toast:a1" }, ToastButton { label: "Show in folder", uri: "sdm-toast:b2" }];
        let x = toast_xml("Done & dusted", "<x>.zip", Some("sdm-toast:c3"), &b);
        assert!(x.starts_with(r#"<toast activationType="protocol" launch="sdm-toast:c3">"#), "{x}");
        assert!(x.contains("<text>Done &amp; dusted</text><text>&lt;x&gt;.zip</text>"), "{x}");
        assert!(x.contains(r#"<actions><action content="Open" activationType="protocol" arguments="sdm-toast:a1"/><action content="Show in folder""#), "{x}");
        // No buttons, no launch: a plain toast.
        let plain = toast_xml("t", "b", None, &[]);
        assert!(!plain.contains("actions") && !plain.contains("launch"), "{plain}");
        // Windows shows at most five buttons.
        let many = [ToastButton { label: "x", uri: "u" }; 7];
        assert_eq!(toast_xml("t", "b", None, &many).matches("<action ").count(), 5);
        assert_eq!(file_uri(Path::new(r"C:\My Files\a#1.zip")), "file:///C:/My%20Files/a%231.zip");
    }
}

#[cfg(all(test, windows))]
mod adapter_tests {
    #[test]
    fn lists_the_adapters_of_this_pc() {
        let list = super::adapters();
        // A PC running the tests is online through at least one adapter with an IPv4 address.
        assert!(list.iter().any(|a| a.up && a.addrs.iter().any(|ip| ip.is_ipv4())), "{} adapters", list.len());
        assert!(list.iter().all(|a| !a.name.is_empty() && !a.addrs.iter().any(|ip| ip.is_loopback())));
        let up = list.iter().find(|a| a.up).unwrap();
        assert_eq!(super::adapter_addrs(&up.name.to_uppercase()).as_deref(), Some(&up.addrs[..]), "names match case-insensitively");
        assert_eq!(super::adapter_addrs("no adapter has this name"), None);
        eprintln!("{} adapters, {} up", list.len(), list.iter().filter(|a| a.up).count());
    }
}
